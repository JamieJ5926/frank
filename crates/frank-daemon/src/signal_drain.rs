//! SIGTERM, SIGINT, SIGHUP, SIGQUIT, the wire `stop` op and the wire `handover` op: the first five
//! drain, and the last one hands the lanes to the next daemon and exits at once. Each writes one
//! `frank-daemon: exiting: <reason>` line naming itself (which signal, or the wire op) when it
//! arrives, before anything waits, so a drain that hangs or is killed still names its cause.
//!
//! A drain refuses new turns and lanes and lets the admitted ones finish, for at most
//! `daemon.drainSecs`, then stops the daemon. A turn or a lane still running when the budget runs
//! out is cancelled and the process exits, because a hung provider must not keep the daemon alive;
//! every session's descriptor and transcript is on disk either way. The lanes that the timeout
//! cancels have their process groups killed before that exit, so the next start never resumes a lane
//! whose processes this exit killed. A second signal exits at once and kills nothing: the lanes it
//! leaves `Running` keep the background jobs their journals name, and the next start resumes each one
//! as after a crash.
//! Every exit here first waits for the refill pool's store write ([`close_refill_store`]), for at most
//! `daemon.drainSecs`, or `daemon.joinGraceSecs` plus `daemon.abortGraceMs` once a second signal has
//! forced the exit. A further signal ends the longer wait.
//! A wire `stop` starts the same drain, so a chat attached mid-turn is never cut off by whichever
//! client asks for the stop.
//!
//! A handover is what a restart asks for, and it waits for nothing: it refuses new turns and lanes,
//! lists the running lanes in a file, and exits at once. The daemon that starts next resumes each
//! listed lane from its transcript, and each chat turn the exit cut, which the handover marks on the
//! session's descriptor first. See [`hand_over`].
//!
//! Source: old Frank `crates/frank_daemon/src/signal_drain.rs` (129 lines) at b134a9536 for the
//! first-signal and second-signal transition and the forced exit. Reshaped: the settle wait is the
//! registry's shutdown, which reads the sessions themselves, and the wait is `daemon.drainSecs`
//! rather than `FRANK_DRAIN_TIMEOUT_SECS`.

use std::cell::RefCell;
use std::future::Future;
use std::io::{self, Write};
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use frank_archive::session_archive::lane_facts;
use frank_rpc::daemon::StateWord;
use frank_settings::remote::Machine;
use frank_settings::session_search::SessionSearchSettings;
use tokio::signal::unix::{Signal, SignalKind, signal};

use crate::{Daemon, Settled, signal_note};

/// One stream per stop signal, each with its number and the name the log prints.
pub struct StopSignals(Vec<(i32, &'static str, Signal)>);

impl StopSignals {
    /// Resolves with the number and name of the next stop signal to arrive.
    async fn next(&mut self) -> (i32, &'static str) {
        std::future::poll_fn(|context| {
            for (number, name, stream) in &mut self.0 {
                if stream.poll_recv(context).is_ready() {
                    return Poll::Ready((*number, *name));
                }
            }
            Poll::Pending
        })
        .await
    }
}

/// Take the stop signals: the note handler first (`signal_note`), then tokio's streams, which
/// chain to it. `serve` calls this before anything else it does, so a signal that arrives while the
/// daemon is still starting is held by its stream and drained on as soon as the driver runs, rather
/// than ending the process by default with no line. A stream that cannot be installed leaves the
/// signals at what they were and says so, rather than failing the daemon.
pub fn take_stop_signals() -> Option<StopSignals> {
    let noted = signal_note::install();
    let streams = noted
        .armed()
        .iter()
        .map(|(number, name)| Ok((*number, *name, signal(SignalKind::from_raw(*number))?)))
        .collect::<io::Result<Vec<_>>>();
    match streams {
        Ok(streams) => Some(StopSignals(streams)),
        Err(error) => {
            noted.restore();
            eprintln!(
                "frank-daemon: stop-signal handler install failed; default disposition kept: {error}"
            );
            None
        }
    }
}

/// Start the drain driver on the signals `take_stop_signals` took, when it took any.
pub fn install(
    daemon: Rc<Daemon>,
    stops: Option<StopSignals>,
    drain_secs: u64,
    join_grace_secs: u64,
    abort_grace: Duration,
    signal_sender_argv_max_chars: usize,
) {
    if let Some(stops) = stops {
        crate::slow_step::spawn_named("signal_drain_drive", drive(
            daemon,
            stops,
            Duration::from_secs(drain_secs),
            Duration::from_secs(join_grace_secs),
            abort_grace,
            signal_sender_argv_max_chars,
            Rc::new(RefCell::new(None)),
        ));
    }
}

/// How the daemon was asked to end.
enum Asked {
    /// A stop signal or the wire `stop` op, named for the log: drain under `daemon.drainSecs`. The
    /// number is the signal's, or 0 for the wire `stop`, which has no sender to record.
    Drain(i32, &'static str),
    /// The wire `handover` op: leave the lanes to the next daemon and exit at once.
    Handover,
}

async fn drive(
    daemon: Rc<Daemon>,
    mut stops: StopSignals,
    drain_cap: Duration,
    grace: Duration,
    abort_grace: Duration,
    signal_sender_argv_max_chars: usize,
    signal_exit: SignalExitCell,
) {
    let asked = tokio::select! {
        (number, name) = stops.next() => Asked::Drain(number, name),
        () = daemon.drain_requested() => Asked::Drain(0, "wire stop"),
        () = daemon.handover_requested() => Asked::Handover,
    };
    daemon.begin_drain();
    let (cause, drain_cap) = match asked {
        Asked::Handover => return hand_over(&daemon, "wire handover received", &mut stops, &signal_exit).await,
        Asked::Drain(number, name) => {
            // A stop signal, unlike the wire stop and handover, has a sender to name. Read it
            // now, out of signal context but before any exit path: every way out below (hand
            // over, drain, force exit) then already has the sender's log line; its restart row
            // is written at that exit door, where the turns it cut are known.
            if number != 0 {
                record_signal_sender(&signal_exit, number, name, signal_sender_argv_max_chars);
            }
            // A running inbox expiry delivers before the registry stops and refuses it. A second
            // signal still exits at once, and the wait comes out of the drain budget.
            let began = tokio::time::Instant::now();
            tokio::select! {
                () = crate::inbox::settle(&daemon, drain_cap) => {}
                second = stops.next() => {
                    close_refill_store(grace + abort_grace, stops.next()).await;
                    force_exit(&daemon, &format!("{} received during the drain; forcing exit", second.1), &signal_exit);
                }
            }
            (name, drain_cap.saturating_sub(began.elapsed()))
        }
    };
    // A stop with lanes running lists them for the next start and exits, as a handover does. The
    // drain below would cancel each lane (`shutdown` cancels every running lane as it begins), and
    // a cancelled lane is never resumed. A failed list write leaves the drain to run, and says so.
    if daemon.registry().lanes_in_flight() > 0 {
        match commit_lane_list(&daemon) {
            Ok(_) => return hand_over(&daemon, &format!("{cause} received, lanes kept for the next start"), &mut stops, &signal_exit).await,
            Err(err) => eprintln!("frank-daemon: {cause} received, lanes not listed, draining: {err:#}"),
        }
    }
    daemon.activation().mark_draining();
    // What the drain is about to wait for, so the log says whether it waited on a turn, a lane or
    // nothing: a drain that read turns alone settled here with a lane still running and left no
    // trace of it.
    let (lanes, turns) = (
        daemon.registry().lanes_in_flight(),
        daemon.registry().running_turns(),
    );
    crate::log::exiting(&format!(
        "{cause} received, draining for at most {drain_cap:?} with {lanes} lanes and {turns} turns running"
    ));

    let shutdown = daemon.registry().shutdown(drain_cap, grace, abort_grace);
    tokio::pin!(shutdown);
    tokio::select! {
        outcome = &mut shutdown => match outcome {
            Settled::Settled => {
                let owed = daemon.registry().drain_released_jobs();
                close_refill_store(daemon.drain_cap, stops.next()).await;
                if crate::registry::exit_without_dropping_jobs(owed) {
                    // `request_stop` drops the runtime. That runs `Jobs::drop` and each
                    // supervisor's `GroupGuard`, and both kill a plain background job the drain
                    // did not owe. Exit the way a handover does.
                    kill_lanes_then_exit(
                        &daemon,
                        "drain settled with background jobs the drain did not owe; leaving them for the next daemon",
                        &signal_exit,
                        0,
                    );
                }
                // The settled drain cut no turn: the exit-door row says so.
                signal_exit.take().map(|pending| pending.write(&daemon, 0));
                eprintln!("frank-daemon: work settled, stopping");
                daemon.request_stop();
            }
            Settled::TimedOut { turns, lanes } => {
                close_refill_store(daemon.drain_cap, stops.next()).await;
                kill_lanes_then_exit(
                    &daemon,
                    &format!("drain timed out with {turns} turns and {lanes} lanes running; forcing exit"),
                    &signal_exit,
                    turns,
                )
            }
        },
        second = stops.next() => {
            close_refill_store(grace + abort_grace, stops.next()).await;
            force_exit(&daemon, &format!("{} received during the drain; forcing exit", second.1), &signal_exit);
        }
    }
}

/// Lets the refill pool's store write in flight, and those queued for it, finish before the process
/// goes, and starts no later one. Returns at once when there is none. `cap` bounds the wait, and `cut`,
/// a further stop signal, ends it early.
async fn close_refill_store<T>(cap: Duration, cut: impl Future<Output = T>) {
    let given_up = tokio::select! {
        biased;
        () = crate::lanes::refill::close_store() => return,
        () = tokio::time::sleep(cap) => format!("after {cap:?}"),
        _ = cut => "on a further stop signal".to_owned(),
    };
    crate::log::line(&format!(
        "frank-daemon: a refill store write was still running {given_up}; exiting without waiting for it"
    ));
}

/// What a stop signal owes its restart row: the sender text the exit door files as the caller.
/// Written by [`SignalExit::write`], never here, because the turns it cut are known only at
/// the exit door: a settled drain cuts none, a handover cuts the turns still running at it, a
/// timed-out drain the turns `Settled::TimedOut` still counts, a second signal the turns still
/// running when it lands.
struct SignalExit {
    caller: String,
}

impl SignalExit {
    fn write(&self, daemon: &Daemon, turns_cut: usize) {
        let written = crate::self_reload::append_restart(daemon, "signal", "-", turns_cut, Some(&self.caller));
        if let Err(error) = written {
            let _ = writeln!(io::stderr(), "frank-daemon: signal restart row not written: {error}");
        }
    }
}

/// The exit-door cell [`drive`] shares with the exit functions below.
type SignalExitCell = Rc<RefCell<Option<SignalExit>>>;

/// Name who sent the stop signal on `number`, in `daemon.log` beside the note handler's received
/// line, and hold the sender text for the exit door's `restarts.tsv` row (why `signal`, new build
/// `-`, caller as the sixth column). The sender pid comes from the handler's one atomic store
/// (`frank_proc::signal_sender`); describing it and walking its parent chain happen here, out of
/// signal context, where a sender that slept stays readable and one that already exited reads as
/// gone, never as an empty cell.
///
/// Identifying the sender must never stop the drain that follows: this runs after `begin_drain` and
/// before the lane handover and the second-signal select, in a detached task, so a panic here
/// would leave a draining daemon no stop can finish. The computation therefore runs under
/// `catch_unwind` (the panic hook has already named any panic in the log), failures read as the
/// could-not-be-read line, and no reporting here panics: the stderr fallback ignores its write.
/// The walk itself cannot fail its caller -- a thread that cannot be created, a probe that fails
/// or runs over the whole-walk budget, and a sender that vanishes all read as unknown/exited.
///
/// The work runs on a named thread joined for at most [`SENDER_BUDGET`], cut off by the same total
/// the chain walk uses (`PROBE_TIMEOUT` x2, `describe` included): a stalled filesystem or a full
/// stderr pipe then delays the handover, the drain and the second-signal select by that bound at
/// most, never without bound. A thread that outlives the budget finishes its write (the sink lock
/// still lands the line) or is left behind; it touches nothing the driver reads, takes only the
/// sender pid and the cap, and its result reaches the cell through a channel, so it writes no
/// `Rc` the driver owns.
fn record_signal_sender(cell: &SignalExitCell, number: i32, name: &str, max_chars: usize) {
    let pid = frank_proc::signal_sender::take(number);
    let (sender, receiver) = std::sync::mpsc::channel();
    let owned_name = name.to_owned();
    let spawned = std::thread::Builder::new()
        .name("signal-sender".to_owned())
        .spawn(move || {
            let caller = computed_caller(pid, max_chars);
            crate::log::line(&format!("frank-daemon: signal sender {caller} ({owned_name})"));
            let _ = sender.send(caller);
        });
    if spawned.is_err() {
        let caller = computed_caller(pid, max_chars);
        crate::log::line(&format!("frank-daemon: signal sender {caller} ({name})"));
        *cell.borrow_mut() = Some(SignalExit { caller });
        return;
    }
    if let Ok(caller) = receiver.recv_timeout(SENDER_BUDGET) {
        *cell.borrow_mut() = Some(SignalExit { caller });
    }
}

/// How long [`record_signal_sender`]'s thread may hold the drain before the driver proceeds.
/// The chain walk budgets its probes at `PROBE_TIMEOUT` each under one whole-walk deadline, so
/// two of those bound the walk plus `describe` (sysctl or `/proc` reads, no subprocess).
const SENDER_BUDGET: Duration = Duration::from_millis(1_000);

fn computed_caller(pid: Option<u32>, max_chars: usize) -> String {
    let caller = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sender_line(pid, max_chars)));
    let caller = caller.unwrap_or_else(|_| match pid {
        Some(pid) => format!("pid {pid} sender could not be read"),
        None => "signal sender could not be read".to_owned(),
    });
    caller.replace(['\t', '\n', '\r', ':'], " ")
}

/// The sender text [`record_signal_sender`] logs and files: `pid {pid} {described} {chain}` for a
/// sender that could be read, the exited form for one that was already gone, and
/// `signal sender unknown` when the signal carried no pid. Never the empty string.
fn sender_line(pid: Option<u32>, max_chars: usize) -> String {
    match pid {
        Some(pid) => {
            let described = frank_proc::signal_sender::describe(pid, max_chars);
            if described == "(exited)" {
                format!("pid {pid} sender exited before it could be read")
            } else {
                // The stop-row shape rooted at the sender: `pid {pid} {chain} cwd … depth=…
                // socket=…`, with the sender's own `describe` (its argv, cut to the cap; empty at
                // a zero cap) ahead of the chain the walker read from it.
                let chain = frank_daemon_control::daemon_spawn::caller_chain_from(pid, max_chars);
                let chain = chain.strip_prefix(&format!("pid {pid} ")).unwrap_or(&chain);
                if described.is_empty() {
                    format!("pid {pid} {chain}")
                } else {
                    format!("pid {pid} {described} {chain}")
                }
            }
        }
        None => "signal sender unknown".to_owned(),
    }
}

/// A drain that has settled, or timed out, has cancelled its lanes (`shutdown`), and their `Cancelled`
/// rows no next start resumes. Their process groups die here, since the forced exit skips the drops
/// that would end them. A plain background job's group is not a lane's, so it survives.
fn kill_lanes_then_exit(daemon: &Daemon, reason: &str, signal_exit: &SignalExitCell, turns_cut: usize) -> ! {
    frank_proc::process_groups::kill_lane_groups();
    // The settled-with-jobs door cut no turn (`shutdown` settled); the timed-out door cuts the
    // turns its outcome still counts, sampled under the join that followed it.
    signal_exit.take().map(|pending| pending.write(daemon, turns_cut));
    force_exit(daemon, reason, signal_exit)
}

/// Exit at once, skipping teardown. The line goes straight to the log, because a forced exit drops
/// nothing and every other line in `daemon.log` is stamped and rotated. The socket and the
/// activation record are the two things a later start reads, so those two are cleaned first.
/// It kills no lane group: a second signal can land before `shutdown` has cancelled the lanes, and
/// the lanes it leaves `Running` are the next start's to resume.
fn force_exit(daemon: &Daemon, reason: &str, signal_exit: &SignalExitCell) -> ! {
    // A second signal can land before `shutdown` has cancelled the lanes, and this exit kills no
    // lane group, so a stopped one would otherwise stay frozen forever.
    daemon.lanes().release_all_throttles();
    signal_exit.take().map(|pending| pending.write(daemon, daemon.registry().running_turns()));
    crate::log::exiting(&format!("pid {}: {reason}", std::process::id()));
    let _ = std::fs::remove_file(daemon.paths().socket());
    crate::activation::Activation::new(daemon.paths().clone(), frank_rpc::daemon::build_id().sha)
        .mark_stopped();
    // Sent last, so the exit is published before the event; blocking because this exit is sync.
    crate::notify::send_blocking(
        daemon.lanes().settings(),
        &format!("frank-daemon: daemon exit: {reason}"),
    );
    // A forced exit is still the stop the user asked for, so it exits 0: a service manager restarts
    // a daemon only after a non-zero exit (`frank daemon install-service`). A crash keeps its code.
    frank_session::session::store::flush_transcript_writer();
    crate::orch::flush_orch_writer();
    crate::lanes::runtime::lane_files::flush();
    crate::descriptor::flush_descriptor_writer();
    frank_lanes::board::flush();
    crate::log::flush();
    frank_proc::process_groups::flush_records();
    frank_tools_lanes::msg::flush();
    std::process::exit(0)
}

/// Hand the lanes to the daemon that starts next and exit at once. A lane is a model API loop, so
/// a restart must neither wait for one nor cancel one: refusing new work and listing every running
/// lane for the next start is the whole of it. The next daemon resumes each listed lane from its
/// transcript. A running chat turn is cut by the exit, so `hand_over` marks its session first and
/// `Registry::resume_cut_turns` continues it in the next daemon.
///
/// The exit skips the teardown a drained stop runs, because dropping a running lane is what settles
/// its row and removes a write lane's worktree: that is the work the restart is meant to keep. The
/// forwards and the two files a later start reads are cleaned first, as a forced exit cleans them.
async fn hand_over(daemon: &Daemon, how: &str, stops: &mut StopSignals, signal_exit: &SignalExitCell) {
    // The wire handler and the stop path both wrote the lane list before this. Finish and exit. A
    // second write here would be able to fail after the client was told the handover succeeded.
    let handed = daemon.registry().hand_over();
    // The handover cuts exactly the turns it marked.
    signal_exit.take().map(|pending| pending.write(daemon, handed.turns));
    finish_handover(
        daemon,
        how,
        handed,
        |activation| activation.mark(StateWord::Stopped),
        None,
    )
    .await;
    // A reload keeps the socket: its exec hands the listener to the next image (`exec_handed`). This
    // exit has no successor image to adopt it, so the file goes here.
    daemon.listener.remove_socket();
    lane_facts::await_pending_writes(&daemon.lanes().settings().get::<SessionSearchSettings>()).await;
    // The lock stays held through this notice: the lanes this handover leaves running are still
    // executing here, and a successor that took the lock would resume them beside this process.
    crate::notify::send_and_wait(
        daemon.lanes().settings(),
        "frank-daemon: daemon exit: handover",
    )
    .await;
    frank_tools::jobs::Jobs::settle_starts().await;
    close_refill_store(daemon.drain_cap, stops.next()).await;
    frank_session::session::store::flush_transcript_writer();
    // The lanes kept running through the awaits above, so their rows are stored only now, with no
    // await left in which they could spend more.
    daemon.lanes().orch().persist_running_rows();
    crate::orch::flush_orch_writer();
    crate::lanes::runtime::lane_files::flush();
    crate::descriptor::flush_descriptor_writer();
    frank_lanes::board::flush();
    crate::log::flush();
    frank_proc::process_groups::flush_records();
    frank_tools_lanes::msg::flush();
    std::process::exit(0)
}

/// A missing handover list is a refused handover. `Ok` is the only result that may exit or
/// answer ok. Swallowing the write error is what made the next start settle every running lane.
pub fn handover_list_missing(write: anyhow::Result<()>) -> anyhow::Result<()> {
    write.map_err(|err| {
        anyhow::anyhow!(
            "cannot write the handover lane list, so the next start would settle these lanes: {err:#}"
        )
    })
}

/// Snapshot the running lanes and write `handover-lanes`. `Err` means the list is not on disk:
/// the daemon must stay up, keep admitting work, and must not answer ok. Cut turns are marked
/// only after the write, so a refused handover leaves no `cutTurn` behind.
pub(crate) fn commit_lane_list(daemon: &Daemon) -> anyhow::Result<crate::registry::Handed> {
    // A stop already in force (a drain, or a reload's wait) stays in force after a failed write:
    // only the stop this call sets is cleared.
    let already_stopping = daemon.registry().is_stopping();
    daemon.registry().begin_stop();
    if let Err(err) = handover_list_missing(daemon.lanes().write_handover(daemon.paths().dir())) {
        if !already_stopping {
            daemon.registry().clear_stop();
        }
        return Err(err);
    }
    Ok(daemon.registry().hand_over())
}

/// Everything a handover does before the process goes, once [`commit_lane_list`] has landed.
/// `how` names the way out in the `exiting` line.
async fn finish_handover(
    daemon: &Daemon,
    how: &str,
    handed: crate::registry::Handed,
    publish: impl FnOnce(&crate::activation::Activation),
    carry_machines: Option<&[Machine]>,
) {
    crate::log::exiting(&format!(
        "pid {}: {how} with {} lanes left running and {} turns cut for the next daemon to resume",
        std::process::id(),
        handed.lanes,
        handed.turns
    ));
    match carry_machines {
        // A compatible exec target keeps the unchanged live reverse forwards and relay listeners
        // open across the exec; exec_handed hands their descriptors over in the environment.
        Some(machines) => {
            daemon.forwards.stop_for_exec(Some(machines)).await;
            daemon.relay_listeners.retain_for_exec(machines);
        }
        None => {
            daemon.forwards.stop().await;
            daemon.relay_listeners.stop().await;
        }
    }
    // The record names the state before the socket goes: a lane verb that finds no socket then reads
    // Pending, and retries through the reload, instead of reading Ready and giving up.
    publish(daemon.activation());
}

/// Write the lane list, then stop or prepare for carry the forwards and relay listeners and clean
/// the two files a later start reads.
/// A write failure returns before any of that: the daemon stays up and the caller must not exec
/// or exit. The wire handover commits in the handler so ok is sent only after the write, then
/// the drain finishes and exits. `carry_machines` is `Some` only when the exec target supports relay
/// handover and `machines` are its target `[machines]` rows.
pub(crate) async fn prepare_handover(
    daemon: &Daemon,
    how: &str,
    reload_ready_secs: u64,
    version_line: &str,
    carry_machines: Option<Vec<Machine>>,
) -> anyhow::Result<crate::registry::Handed> {
    let handed = commit_lane_list(daemon)?;
    let ready_by_ms = frank_types::now_ms() + reload_ready_secs * 1000;
    finish_handover(
        daemon,
        how,
        handed,
        |activation| activation.mark_reloading(ready_by_ms, version_line),
        carry_machines.as_deref(),
    )
    .await;
    lane_facts::await_pending_writes(&daemon.lanes().settings().get::<SessionSearchSettings>()).await;
    close_refill_store(daemon.drain_cap, std::future::pending::<()>()).await;
    daemon.lanes().orch().persist_running_rows();
    Ok(handed)
}
