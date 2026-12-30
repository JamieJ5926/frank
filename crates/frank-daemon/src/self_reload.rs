//! Execs the daemon onto a newly installed binary at its own path, handing its
//! running lanes and turns to the new image as a handover does. The change detector and the probe are
//! `crate::binary_fingerprint`; this module adds an exec at the same argv and the change note the
//! reloaded image leaves for its reattached chats.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use frank_runtime::generation::InputStamp;
use frank_update::update::InstallPolicy;
use frank_rpc::commands::reload::FORCE_HINT;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::daemon::restart_log::install_throttle_window_secs;
use frank_settings::daemon::DaemonSettings;
use frank_settings::remote::{Machine, MachinesSettings};
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::update::{UpdateSettings, RELOAD_DEFERRED_PREFIX};

use crate::Daemon;
use crate::binary_fingerprint::{SelfBinaryWatch, probe_exe_with_prefix};
use crate::notify::send_cancel;
use crate::transport::reload_gate::{cancel_for_stop, exec_gate_open};

const FRANK_PREFIX: &str = "frank-daemon ";

/// Under `update.install = quiet` the exec waits while the daemon has work in flight (a turn running or
/// queued, or a lane running), so a reload never cuts it. The other policies never hold.
pub(crate) fn quiet_holds(install: InstallPolicy, in_flight: usize) -> bool {
    install == InstallPolicy::Quiet && in_flight > 0
}

/// The stable launcher for a binary inside a generation: `<prefix>/.frank-install/generations/<id>/<name>`
/// becomes `<prefix>/<name>`, the entry `publish` links through `.frank-install/current`, so repointing
/// `current` changes what the launcher resolves to without touching the running file. `None` outside a
/// generation, where the running path is already the stable one.
fn stable_launcher(binary: &Path) -> Option<PathBuf> {
    let name = binary.file_name()?;
    let generation = binary.parent()?;
    let generations = generation.parent()?;
    let root = generations.parent()?;
    if generations.file_name().is_none_or(|part| part != "generations") {
        return None;
    }
    if root.file_name().is_none_or(|part| part != ".frank-install") {
        return None;
    }
    Some(root.parent()?.join(name))
}

/// Starts the one watch for this process and drives it on one spawned task. `poll` is the
/// `reloadBinaryPollSeconds` settings key, where 0 counts as 1 (`Settings::reload`); the watch polls
/// on it whatever `reloadBinary` says. `min_interval` is the throttle the caller passes: a ready
/// binary execs only once it has passed since start or the last reload. The caller passes zero when
/// `reloadBinary` is on, so the daemon's own reload runs at once. The watch still polls every tick,
/// so a newer binary seen earlier waits in `ready` until the interval ends.
pub(crate) fn spawn(
    daemon: Rc<Daemon>,
    poll: Duration,
    min_interval: Duration,
    install: InstallPolicy,
) {
    // A daemon started from a generation watches its stable launcher, not the physical file:
    // flipping `.frank-install/current` leaves the physical file untouched, so a watch on it never
    // sees the new generation. `daemon.binary` stays the running exe (the explicit reload's
    // fallback); the launcher is only this watcher's path.
    let launcher = stable_launcher(&daemon.binary);
    let watched = launcher.clone().unwrap_or_else(|| daemon.binary.clone());
    let watch = match SelfBinaryWatch::start(watched) {
        Ok(watch) => watch,
        Err(error) => {
            eprintln!("frank daemon: self-reload watch not started: {error}");
            return;
        }
    };
    eprintln!(
        "frank daemon: self-reload watch started, poll {poll:?}, min interval {min_interval:?}"
    );
    crate::slow_step::spawn_named("self_reload_watch", drive(daemon, watch, launcher, poll, min_interval, install));
}

async fn drive(
    daemon: Rc<Daemon>,
    mut watch: SelfBinaryWatch,
    launcher: Option<PathBuf>,
    poll: Duration,
    min_interval: Duration,
    install: InstallPolicy,
) {
    let mut tick = tokio::time::interval(poll);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let started = tokio::time::Instant::now();
    // Set only here: an exec ends this process, so the start is the only reload point.
    let last_reload = started;
    let mut ready = None::<String>;
    // The candidate `ready`'s probe ran on: the launcher canonicalized for a generation daemon,
    // the watched path otherwise. The exec runs this file, rechecked against the launcher below.
    let mut ready_exe = None::<PathBuf>;
    // The loader input stamp at the last refusal. A refused binary is tried again only once that stamp moves
    // or a newer binary is probed. The stamp is read on a tick only while a newer binary waits.
    let mut refused_under = None::<InputStamp>;
    loop {
        tick.tick().await;
        if watch.poll() {
            let candidate = watch_candidate(&watch, launcher.as_deref());
            ready = probe(candidate.clone()).await;
            ready_exe = ready.as_ref().map(|_| candidate);
            refused_under = None;
        }
        // The install path takes the same drain an explicit reload takes, for up to daemon.drain_secs:
        // each running turn finishes or parks before its next model request, and the handover cuts the
        // parked turns and any turn still in a tool call or a model reply at the deadline.
        let Some(version_line) =
            ready.clone().filter(|_| exec_gate_open(&daemon, last_reload, min_interval, install))
        else {
            continue;
        };
        // Read before the check, so an edit made during the check reads as newer on the next tick.
        let under = loader_stamp(&daemon);
        if refused_under == Some(under) {
            continue;
        }
        let argv = match reload_argv(&daemon, false, &None, &load_reload_settings(&daemon)) {
            Ok(argv) => argv,
            Err(_) => {
                // reload_argv has already written the refusal to daemon.log.
                refused_under = Some(under);
                continue;
            }
        };
        crate::inbox::settle(&daemon, daemon.drain_cap).await;
        daemon.registry().begin_reload_drain();
        settle_reload_drain(&daemon).await;
        // A stop that began during the drain owns the stop flags: no handover, no exec, no clear_stop.
        if daemon.is_draining() {
            continue;
        }
        crate::notify::send_exec_notice(&daemon, &version_line).await;
        // The notice waits up to daemon.notifyTimeoutSecs. A lane admitted or a stop begun in that wait
        // must still hold the exec, so the gate is read again: no await lies between it and prepare_handover.
        if !exec_gate_open(&daemon, last_reload, min_interval, install) {
            if !daemon.is_draining() {
                daemon.registry().clear_stop();
            }
            continue;
        }
        // Recheck the resolution before exec: `current` may have flipped again during the drain or
        // the notice wait, leaving `ready_exe` a generation the launcher no longer names. Drop the
        // stale candidate; the next tick's poll sees the flip and probes the new generation.
        if let Some(launcher) = &launcher {
            let resolved = std::fs::canonicalize(launcher).ok();
            if resolved.is_none() || ready_exe != resolved {
                if !daemon.is_draining() {
                    daemon.registry().clear_stop();
                }
                ready = None;
                ready_exe = None;
                continue;
            }
        }
        let exe = ready_exe
            .clone()
            .unwrap_or_else(|| watch.binary().to_path_buf());
        let carry = crate::transport::reload_gate::target_carry(&exe).await;
        let carry_machines = relay_carry_machines(&daemon, carry.relay_carry);
        let handed = match crate::signal_drain::prepare_handover(
            &daemon,
            "new binary installed, exec'ing it",
            daemon.reload_ready_secs,
            &version_line,
            carry_machines,
        )
        .await
        {
            Ok(handed) => handed,
            Err(error) => {
                eprintln!("frank daemon: self-reload handover refused, still serving: {error:#}");
                if !daemon.is_draining() {
                    daemon.registry().clear_stop();
                }
                send_cancel(&daemon, &version_line, &format!("{error:#}")).await;
                ready = None;
                ready_exe = None;
                continue;
            }
        };
        exec_handed(
            &daemon,
            &exe,
            &version_line,
            handed,
            carry.takes_fd,
            argv,
            "install",
            None,
        )
        .await;
    }
}

/// Whether the watcher may exec a newer binary now. It waits out `daemon.reloadMinIntervalSecs`
/// from the start, an explicit reload's drain (which the exec would cut short), and a stop's drain:
/// an exec during a stop would discard the stop. `held` is the `update.install = quiet` hold on work in flight.
pub(crate) fn watcher_may_exec(
    now: tokio::time::Instant,
    last_reload: tokio::time::Instant,
    min_interval: Duration,
    reload_waiting: bool,
    draining: bool,
    held: bool,
) -> bool {
    now >= last_reload + min_interval && !reload_waiting && !draining && !held
}

/// The loader input stamp of the running generation: `input_stamp` over every input the daemon's own start read
/// (the settings layers, the trust store, `models.toml`, `accounts.toml`, the roles, skills, prompts, playbooks,
/// profiles and plugins). A refused reload is retried when a fix to any of them moves it.
fn loader_stamp(daemon: &Daemon) -> InputStamp {
    frank_runtime::generation::input_stamp(&daemon.lanes().generation().setup)
}

/// The file a changed watch probes: for a generation daemon, the launcher canonicalized, so the
/// probe and the exec run the physical file `current` names now; otherwise the watched path.
fn watch_candidate(watch: &SelfBinaryWatch, launcher: Option<&Path>) -> PathBuf {
    launcher
        .and_then(|launcher| std::fs::canonicalize(launcher).ok())
        .unwrap_or_else(|| watch.binary().to_path_buf())
}

/// The probe of a candidate binary: its first line, or the error that names why it failed.
async fn probe_line(exe: PathBuf) -> Result<String, String> {
    let shown = exe.display().to_string();
    match tokio::task::spawn_blocking(move || probe_exe_with_prefix(&exe, FRANK_PREFIX)).await {
        Ok(line) => line,
        Err(error) => Err(format!("probe task for {shown} failed: {error}")),
    }
}

/// `poll` has already moved the stored fingerprint, so a failed probe is not
/// retried on later ticks for the same binary.
async fn probe(exe: PathBuf) -> Option<String> {
    let shown = exe.display().to_string();
    match probe_line(exe).await {
        Ok(line) => Some(line),
        Err(error) => {
            eprintln!("frank daemon: self-reload probe failed for {shown}, still serving: {error}");
            None
        }
    }
}

/// The target machines whose unchanged relay endpoints the image can carry across exec: `Some` when it
/// carries the relay handover marker and the reload settings load, `None` (the old restart behaviour)
/// for an older target or settings that do not load.
fn relay_carry_machines(daemon: &Daemon, relay_carry: bool) -> Option<Vec<Machine>> {
    if !relay_carry {
        return None;
    }
    load_reload_settings(daemon)
        .ok()
        .map(|generation| generation.setup.global_only.settings.get::<MachinesSettings>().list())
}

/// The exec both reloads run once `prepare_handover` has landed: the idle carry, the change note,
/// then the exec with `argv`, which `reload_argv` built before the drain. It returns only by exiting.
/// The handover stopped every forward and listener not being carried; for a compatible target the
/// unchanged live reverse `-R` leases and relay listeners stay open and are adopted by the next
/// image. A failed exec removes the main socket and exits 1, and the kernel closing the carried
/// lease descriptors on exit kills their ssh tunnels. A target that cannot take the open fd
/// (`takes_fd` false) gets the socket parked at its rename path.
pub(crate) async fn exec_handed(
    daemon: &Daemon,
    exe: &std::path::Path,
    version_line: &str,
    handed: crate::registry::Handed,
    takes_fd: bool,
    argv: Vec<OsString>,
    why: &'static str,
    caller: Option<&str>,
) {
    // A busy handover carries no idle time, so the new image does not exit before the cut
    // turns resume.
    let carry = if handed.turns == 0 && handed.lanes == 0 {
        daemon.idle_for()
    } else {
        Duration::ZERO
    };
    write_reload_note(daemon, version_line);
    match frank_update::update::parse_version_line(version_line) {
        Some((_, new)) => {
            if let Err(error) = append_restart(daemon, why, &new, handed.turns, caller) {
                eprintln!("frank daemon: restart row not written: {error}");
            }
        }
        None => eprintln!(
            "frank daemon: restart row not written: {version_line:?} is not a build line"
        ),
    }
    // A job start in flight is journaled before the exec, so the new image adopts it, and each running
    // `pty: true` command is ended and journaled as cut, because the exec closes its terminal. This must
    // stay the last await: a command started after it would lose its terminal without that.
    frank_tools::jobs::Jobs::settle_for_exec().await;
    // The target was scanned before `prepare_handover`, so the deadline counts from here: prepare_handover's
    // earlier stamp only covers a crash before here.
    let ready_by_ms = frank_types::now_ms() + daemon.reload_ready_secs * 1000;
    daemon
        .activation()
        .mark_reloading(ready_by_ms, version_line);
    // The listener stays open across the exec: the new image adopts this fd instead of rebinding the
    // socket, so no client finds the socket gone between the two images. A failed clear is an exec failure.
    // exec keeps the pid and runs no destructors, so the hold child would outlive it. The release must
    // stay after the last await: a tick at an await would take the hold again.
    daemon.keep_awake.borrow_mut().release();
    // Between clearing close-on-exec on the relay descriptors and `command.exec` inside `exec_self`
    // no await runs (on the current-thread runtime), so each descriptor stays owned by the holder
    // that lent it and no other child can inherit its descriptor number.
    let prepared = daemon
        .listener
        .keep_open_for_exec(!takes_fd)
        .and_then(|listen_fd| relay_for_exec(daemon).map(|relay| (listen_fd, relay)));
    let error = match prepared {
        Ok((listen_fd, relay)) => exec_self(exe, daemon.paths(), carry, argv, listen_fd, &relay),
        Err(error) => error,
    };
    daemon.listener.remove_socket();
    // The pending record stays: it carries the reload deadline, and the next start rolls
    // back to the previous build when that deadline passes with no Ready (not after a same-build
    // reload, which is never rolled back). Marking it
    // stopped here would drop the deadline and leave nothing to roll back.
    crate::log::exiting(&format!(
        "pid {}: self-reload exec failed after the handover, so the next client starts the new build: {error}",
        std::process::id()
    ));
    crate::notify::send_and_wait(
        daemon.lanes().settings(),
        &format!("frank-daemon: daemon exit: exit failed: {error}"),
    )
    .await;
    crate::descriptor::flush_descriptor_writer();
    std::process::exit(1);
}

/// The decision of a started reload, sent once its drain ends: `Ok` when the handover has landed
/// and the exec follows, `Err` with the reason when the reload is cancelled or refused.
pub(crate) type ReloadDecision = tokio::sync::oneshot::Receiver<Result<(), String>>;

/// The settings one reload reads: the generation, or the reason it did not load. Loaded once per reload.
type ReloadLoad = Result<frank_runtime::generation::Generation, String>;

/// The reload's one settings load, `load_start_in` from the daemon's start cwd.
fn load_reload_settings(daemon: &Daemon) -> ReloadLoad {
    frank_runtime::generation::load_start_in(daemon.start_cwd.clone())
        .map(|(_, generation)| generation)
        .map_err(|error| {
            format!(
                "the settings under {} did not load: {error:#}",
                daemon.agent_dir.display()
            )
        })
}

/// The file a reload probes and execs. `installed` (restart) prefers `update.binDir/frank-daemon` when it
/// exists; otherwise `daemon.binary` while it exists, else that installed copy. Neither refuses. The generation
/// daemon's explicit reload is unchanged: with `installed` it execs the launcher, which resolves
/// through `current` to the live generation at exec time (see `watch_candidate` for the watcher's
/// canonicalized form); without it, it execs the running file when that still exists.
fn reload_target(daemon: &Daemon, load: &ReloadLoad, installed: bool) -> Result<PathBuf, String> {
    pick_reload_target(&daemon.binary, update_bin_dir(daemon, load), installed)
}

/// The first existing file of `binary` and `bin_dir/frank-daemon`, in the order the reload prefers.
fn pick_reload_target(
    binary: &Path,
    bin_dir: Result<PathBuf, String>,
    installed: bool,
) -> Result<PathBuf, String> {
    let installed_exe = bin_dir.map(|dir| dir.join("frank-daemon"));
    let installed_present = installed_exe.as_ref().ok().filter(|exe| exe.exists());
    if let (true, Some(exe)) = (installed, installed_present) {
        return Ok(exe.clone());
    }
    if binary.exists() {
        return Ok(binary.to_path_buf());
    }
    if let Some(exe) = installed_present {
        return Ok(exe.clone());
    }
    let installed_shown = match &installed_exe {
        Ok(exe) => exe.display().to_string(),
        Err(error) => format!("the update.binDir ({error})"),
    };
    Err(format!(
        "cannot find {} or {installed_shown}",
        binary.display()
    ))
}

/// The `update.binDir` the reload's settings resolve to.
fn update_bin_dir(daemon: &Daemon, load: &ReloadLoad) -> Result<PathBuf, String> {
    let generation = load.as_ref().map_err(String::clone)?;
    frank_update::update::install_dirs(&generation.setup.global_only.settings, &daemon.agent_dir)
        .map(|dirs| dirs.bin_dir)
        .map_err(|error| format!("{error:#}"))
}

/// `Op::Reload`: answers the request and, when the installed build differs or `force` is set,
/// starts the reload on a local task. Refused while the daemon drains or another reload waits. The
/// settings under the agent dir that do not load refuse it too, unless `force`, which reloads anyway.
/// The probe is the watcher's; the sha is compared as `write_reload_note` compares it. Nothing
/// is cancelled here: the drain waits up to `daemon.drainSecs` for each running turn to finish or
/// park before its next model request, and the handover lists the running lanes (they are handed
/// over, not waited for).
/// A started reload returns its [`ReloadDecision`], which the request's connection waits on, so the
/// client hears a cancel or a refusal as an error with its request id.
pub(crate) async fn request_reload(
    daemon: &Rc<Daemon>,
    force: bool,
    installed: bool,
    caller: Option<String>,
) -> Result<
    (
        frank_rpc::commands::reload::ReloadOutcome,
        Option<ReloadDecision>,
    ),
    String,
> {
    use frank_rpc::commands::reload::ReloadOutcome;
    if daemon.is_draining() {
        return Err("reload refused: the daemon is already draining".to_owned());
    }
    if daemon.reload_waiting.get() {
        return Err("reload refused: a reload is already waiting for its drain".to_owned());
    }
    // Set before the probe awaits, so a second request cannot pass the check while this one probes.
    daemon.reload_waiting.set(true);
    // The path the daemon started from, not `current_exe()`: after an install renames a new file over
    // the binary, `current_exe()` on Linux names the unlinked file, which cannot be probed or exec'd.
    // When that path is gone, the install's copy in `update.binDir` is the target.
    let load = load_reload_settings(daemon);
    let target = match reload_target(daemon, &load, installed) {
        Ok(target) => target,
        Err(error) => {
            daemon.reload_waiting.set(false);
            return Err(format!(
                "reload refused, still serving: no build to exec: {error}"
            ));
        }
    };
    let (exe, line, to) = match probe_candidate(target).await {
        Ok(found) => found,
        Err(error) => {
            daemon.reload_waiting.set(false);
            return Err(error);
        }
    };
    let from = running_sha();
    if to == from && !force {
        daemon.reload_waiting.set(false);
        return Ok((
            ReloadOutcome::UpToDate {
                build: from.to_owned(),
            },
            None,
        ));
    }
    // A non-forced reload respects the loaded `update.install` policy: `quiet` defers while work is in
    // flight, `manual` defers every unforced reload, and `each-landing` never holds. The old daemon
    // keeps serving; `--force` is the explicit override.
    if !force {
        let install = load.as_ref().ok().map(|generation| {
            generation
                .setup
                .global_only
                .settings
                .get::<UpdateSettings>()
                .install
        });
        if let Some(reason) =
            install.and_then(|install| install.reload_hold(daemon.registry().in_flight()))
        {
            daemon.reload_waiting.set(false);
            let _ = crate::log::write_line(&format!(
                "frank-daemon: {RELOAD_DEFERRED_PREFIX}{reason}"
            ));
            return Err(format!("{RELOAD_DEFERRED_PREFIX}{reason}. {FORCE_HINT}"));
        }
    }
    // A manual reload without `--force` waits out the same install throttle as `tools/install-verify.sh`,
    // so it cannot bypass the batch; `--force` is the explicit override.
    if !force {
        let raw = std::env::var("INSTALL_VERIFY_MIN_INTERVAL_SECS").ok();
        let window = install_throttle_window_secs(raw.as_deref());
        if let Some((age, wait)) =
            install_throttle_refusal(daemon.paths().dir(), window, chrono::Utc::now())
        {
            daemon.reload_waiting.set(false);
            let reason = format!(
                "install throttle: last install/manual reload was {age}s ago, wait {wait}s before the next reload or pass --force"
            );
            let _ = crate::log::write_line(&format!(
                "frank-daemon: reload refused, still serving: {reason}"
            ));
            return Err(format!("reload refused, still serving: {reason}. {FORCE_HINT}"));
        }
    }
    // Before the drain: settings that do not load refuse the reload here, so nothing is drained or
    // handed over and the daemon keeps serving, unless `force` reloads past the refusal.
    let argv = match reload_argv(daemon, force, &caller, &load) {
        Ok(argv) => argv,
        Err(error) => {
            daemon.reload_waiting.set(false);
            return Err(format!("{}. {FORCE_HINT}", error.trim_end()));
        }
    };
    let (decided, decision) = tokio::sync::oneshot::channel();
    crate::slow_step::spawn_named("self_reload_reloading", reloading(
        Rc::clone(daemon),
        exe,
        line,
        to.clone(),
        decided,
        caller,
        argv,
    ));
    Ok((
        ReloadOutcome::Reloading {
            from: from.to_owned(),
            to,
            turns: daemon.registry().running_turns(),
            wait_ms: reload_wait_ms(daemon),
        },
        Some(decision),
    ))
}

/// The budget `reloading` can spend before the exec, in milliseconds: the inbox expiry wait and the
/// drain (each up to `daemon.drainSecs`), the exec notice, the
/// readiness window and the lane-fact write wait `prepare_handover` ends with. The client waits on this
/// number, so it is read from the same settings snapshot those waits use. The steps before those are
/// bounded only by `daemon.startTimeoutMs`: the forward shutdown (`signal_drain::finish_handover`), the
/// job-journal flush (`registry::shutdown`), the target-image scan (`reload_gate::target_carry`) and
/// the end of each running pty command (`Jobs::settle_for_exec`), so that timeout is counted for them.
fn reload_wait_ms(daemon: &Daemon) -> u64 {
    let settings = daemon.lanes().settings();
    let drain = u64::try_from(daemon.drain_cap.as_millis()).unwrap_or(u64::MAX);
    let daemon_settings = settings.get::<DaemonSettings>();
    let notify = daemon_settings.notify_timeout_secs.saturating_mul(1000);
    let ready = daemon.reload_ready_secs.saturating_mul(1000);
    let archive = settings.get::<SessionSearchSettings>().archive_busy_timeout_ms;
    drain
        .saturating_mul(2)
        .saturating_add(notify)
        .saturating_add(ready)
        .saturating_add(archive)
        .saturating_add(daemon_settings.start_timeout_ms)
}

/// The wait both reloads run after `begin_reload_drain`: at most `daemon.drainSecs` for each running
/// turn to finish or park before its next model request. A turn still inside one tool call or one
/// model reply at the cap is handed over all the same, and the new image resumes it.
async fn settle_reload_drain(daemon: &Daemon) {
    let began = std::time::Instant::now();
    if let crate::Settled::TimedOut { turns, lanes } =
        daemon.registry().settle(daemon.drain_cap).await
    {
        eprintln!(
            "frank-daemon: reload drain reached its cap with {turns} turns running; a turn still inside a tool call or a model reply is handed over and resumed by the new build, which also takes {lanes} lanes"
        );
    }
    let _ = crate::log::write_line(&format!(
        "frank-daemon: reload drain ended in {} ms with {} turns parked at a request boundary",
        began.elapsed().as_millis(),
        daemon.registry().parked_turns()
    ));
}

/// The explicit reload after its answer: tells every chat the build it moves to, refuses new turns,
/// waits up to `daemon.drainSecs` for each running turn to finish or park before its next model
/// request (lanes are handed over, not waited for), then hands over and execs. A failed handover keeps the daemon serving with admission open again.
async fn reloading(
    daemon: Rc<Daemon>,
    exe: PathBuf,
    line: String,
    to: String,
    decided: tokio::sync::oneshot::Sender<Result<(), String>>,
    caller: Option<String>,
    argv: Vec<OsString>,
) {
    for entry in daemon.registry().entries() {
        entry.broadcast(frank_rpc::protocol::ServerMsg::Reloading { build: to.clone() });
    }
    crate::inbox::settle(&daemon, daemon.drain_cap).await;
    daemon.registry().begin_reload_drain();
    settle_reload_drain(&daemon).await;
    // A stop that began during the drain owns the stop flags: no handover, no exec, no clear_stop.
    if daemon.is_draining() {
        cancel_for_stop(&daemon, decided, "drain");
        send_cancel(&daemon, &line, "a stop began during the drain").await;
        return;
    }
    let how = match caller.as_deref() {
        Some(who) if !who.trim().is_empty() => format!("explicit reload ({who})"),
        _ => "explicit reload".to_owned(),
    };
    crate::notify::send_exec_notice(&daemon, &line).await;
    // A stop that began during the notice wait owns the stop flags too: no handover, no exec.
    if daemon.is_draining() {
        return cancel_for_stop(&daemon, decided, "notice");
    }
    let carry = crate::transport::reload_gate::target_carry(&exe).await;
    let carry_machines = relay_carry_machines(&daemon, carry.relay_carry);
    match crate::signal_drain::prepare_handover(
        &daemon,
        &how,
        daemon.reload_ready_secs,
        &line,
        carry_machines,
    )
    .await
    {
        Ok(handed) => {
            let _ = decided.send(Ok(()));
            exec_handed(
                &daemon,
                &exe,
                &line,
                handed,
                carry.takes_fd,
                argv,
                "manual",
                caller.as_deref(),
            )
            .await;
        }
        Err(error) => {
            if !daemon.is_draining() {
                daemon.registry().clear_stop();
            }
            daemon.reload_waiting.set(false);
            eprintln!("frank-daemon: reload refused, still serving: {error:#}");
            let _ = decided.send(Err(format!("reload refused, still serving: {error:#}")));
            send_cancel(&daemon, &line, &format!("{error:#}")).await;
        }
    }
}

/// The newest timestamp of an `install` or `manual` row in `dir/restarts.tsv`, or `None` when the
/// file is missing or unreadable or holds no such row. A row needs the five tab-separated fields the
/// other readers require; an unparseable time is skipped.
fn newest_install_or_manual(dir: &Path) -> Option<chrono::DateTime<chrono::Utc>> {
    let text =
        std::fs::read_to_string(dir.join(frank_rpc::daemon::restart_log::RESTARTS_FILE)).ok()?;
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 5 || !matches!(fields[1], "install" | "manual") {
                return None;
            }
            chrono::DateTime::parse_from_rfc3339(fields[0])
                .ok()
                .map(|at| at.with_timezone(&chrono::Utc))
        })
        .max()
}

/// The install throttle's refusal for `dir` at `now`: `Some((age_secs, wait_secs))` when the newest
/// `install` or `manual` row in `restarts.tsv` is younger than `window` seconds, `None` when the
/// throttle is off (`window <= 0`), the file is missing or unreadable, no such row exists, or the
/// window has passed. A future timestamp counts as age 0.
fn install_throttle_refusal(
    dir: &Path,
    window: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<(i64, i64)> {
    if window <= 0 {
        return None;
    }
    let newest = newest_install_or_manual(dir)?;
    let elapsed_ms = (now - newest).num_milliseconds().max(0);
    let window_ms = window.saturating_mul(1000);
    if elapsed_ms >= window_ms {
        return None;
    }
    Some((elapsed_ms / 1000, (window_ms - elapsed_ms).saturating_add(999) / 1000))
}

/// The candidate's path, its probe's first line and its sha with `-dirty` stripped.
async fn probe_candidate(exe: PathBuf) -> Result<(PathBuf, String, String), String> {
    let shown = exe.display().to_string();
    let line = probe_line(exe.clone())
        .await
        .map_err(|error| format!("reload refused: probe failed, still serving: {error}"))?;
    let Some((_, sha)) = frank_update::update::parse_version_line(&line) else {
        return Err(format!(
            "reload refused: {shown} answered {line:?}, not a build line"
        ));
    };
    Ok((exe, line, sha))
}

/// The running build's sha with `-dirty` stripped.
fn running_sha() -> &'static str {
    let sha = frank_rpc::daemon::build_id().sha;
    sha.strip_suffix("-dirty").unwrap_or(sha)
}

/// The argv the reloaded image starts with, built before the drain so a refused reload never reaches the
/// handover: the identity flags this daemon was started with (`--dir`, `--agent-dir` and `--cwd` as given at its
/// start, and its safe floor) and the settings-derived flags the settings under its own agent dir give now. One
/// load per reload, on the event loop, never on a tick: `generation::load_start_in`, the load the new image's
/// start makes, so the check and the flags read the same settings. A load that fails refuses the reload, because
/// the new image would exit at its start after the handover had cut this daemon's socket; the refusal is written
/// to daemon.log once and returned. An argv the new image would not take keeps the argv this process runs with,
/// with one daemon.log line, so a build that fixes that argv is still reached by a reload. With `force` (the
/// explicit reload only) a failed load does not refuse: the reload goes ahead with the argv this process runs
/// with, and daemon.log names the failed check, says the reload was forced, and names who asked (`caller`).
fn reload_argv(daemon: &Daemon, force: bool, caller: &Option<String>, load: &ReloadLoad) -> Result<Vec<OsString>, String> {
    let started = std::time::Instant::now();
    let generation = match load {
        Ok(loaded) => loaded,
        Err(reason) => {
            if !force {
                let _ = crate::log::write_line(&format!(
                    "frank-daemon: reload refused, still serving: {}",
                    reason.replace('\n', " ")
                ));
                return Err(format!("reload refused, still serving: {reason}"));
            }
            let asked_by = match caller.as_deref() {
                Some(who) if !who.trim().is_empty() => format!(
                    ", asked by {}", who.replace(['\t', '\n', '\r'], " ")),
                _ => ", asked by peer pid unknown".to_owned(),
            };
            let _ = crate::log::write_line(&format!(
                "frank-daemon: reload check failed, reload forced{asked_by}: {}; the reload goes ahead with the argv this process runs with",
                reason.replace('\n', " ")
            ));
            return Ok(std::env::args_os().skip(1).collect());
        }
    };
    let limits = frank_daemon_control::limits::limits(&generation.setup.global_only.settings, &daemon.agent_dir);
    let argv = frank_daemon_control::limits::daemon_argv(
        daemon.paths().dir(),
        &daemon.agent_dir,
        &daemon.start_cwd,
        &limits,
    );
    match check_argv(&argv) {
        Ok(()) => {
            let _ = crate::log::write_line(&format!(
                "frank-daemon: reload argv rebuilt from the settings under {} in {} ms on the event loop",
                daemon.agent_dir.display(),
                started.elapsed().as_millis()
            ));
            Ok(argv)
        }
        Err(reason) => {
            let _ = crate::log::write_line(&format!(
                "frank-daemon: reload keeps the current argv: {}",
                reason.replace('\n', " ")
            ));
            Ok(std::env::args_os().skip(1).collect())
        }
    }
}

/// The argv as the reloaded image reads it: UTF-8, and accepted by its own `parse_args`.
fn check_argv(argv: &[OsString]) -> Result<(), String> {
    let text = argv
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("argument {arg:?} is not UTF-8"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    crate::daemon_args::parse_args(&text)
        .map_err(|reason| format!("the rebuilt argv does not parse: {reason}"))?;
    Ok(())
}

/// The relay descriptors kept open across one exec and encoded into the carry environment.
struct RelayForExec {
    listeners: String,
    forwards: String,
    ssh_pids: Vec<i32>,
}

/// Clear close-on-exec on every relay listener and live reverse lease descriptor that survived the
/// handover, building the `<name>:<fd>:<dev>:<ino>` and `<name>:<pid>:<lease_fd>:<stderr_fd>` lists.
/// Runs with no await between its return and `command.exec`.
fn relay_for_exec(daemon: &Daemon) -> std::io::Result<RelayForExec> {
    let mut listener_items = Vec::new();
    for (name, fd, dev, ino) in daemon.relay_listeners.carry_fds() {
        crate::transport::set_close_on_exec(fd, false)?;
        listener_items.push(format!("{name}:{fd}:{dev}:{ino}"));
    }
    let mut forward_items = Vec::new();
    let mut ssh_pids = Vec::new();
    for item in daemon.forwards.relay_carry_for_exec() {
        crate::transport::set_close_on_exec(item.lease_fd, false)?;
        crate::transport::set_close_on_exec(item.stderr_fd, false)?;
        forward_items.push(format!(
            "{}:{}:{}:{}",
            item.name, item.pid, item.lease_fd, item.stderr_fd
        ));
        ssh_pids.push(item.pid as i32);
    }
    Ok(RelayForExec {
        listeners: listener_items.join(","),
        forwards: forward_items.join(","),
        ssh_pids,
    })
}

/// Replaces this process with `exe`, keeping the pid, and starts it with `argv`. Returns only on
/// failure. Stdout and stderr are pointed back at `daemon.log` first: the pipe's reader thread does
/// not survive exec, so leaving fd 1 or fd 2 on that pipe would block the new image once the pipe fills.
/// `carry` is the idle time the new image starts its clock with, read by `carry_from_env`. The
/// children still running (other than adopted relay ssh children, whose new forward supervisors
/// reap them) are handed over in `FRANK_DAEMON_EXEC_CHILDREN`, read by `take_exec_carry`.
fn exec_self(
    exe: &std::path::Path,
    paths: &DaemonPaths,
    carry: Duration,
    argv: Vec<OsString>,
    listen_fd: RawFd,
    relay: &RelayForExec,
) -> std::io::Error {
    if let Err(error) = send_output_to_log(paths) {
        return error;
    }
    let journals = [paths.jobs(), paths.session_jobs()];
    let mut children = crate::group_reaper::exec_children_to_hand(std::process::id() as i32, &journals);
    children.retain(|pid| !relay.ssh_pids.contains(pid));
    let mut command = std::process::Command::new(exe);
    command.args(argv).env(
        "FRANK_DAEMON_IDLE_CARRY",
        format!("{}:{}", std::process::id(), carry.as_millis()),
    );
    command.env(crate::transport::LISTEN_FD_ENV, listen_fd.to_string());
    if !relay.listeners.is_empty() {
        command.env(crate::transport::RELAY_LISTENERS_ENV, &relay.listeners);
    }
    if !relay.forwards.is_empty() {
        command.env(crate::transport::RELAY_FORWARDS_ENV, &relay.forwards);
    }
    if !children.is_empty() {
        let list = children
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        command.env("FRANK_DAEMON_EXEC_CHILDREN", list);
    }
    frank_session::session::store::flush_transcript_writer();
    crate::orch::flush_orch_writer();
    crate::lanes::runtime::lane_files::flush();
    crate::descriptor::flush_descriptor_writer();
    frank_lanes::board::flush();
    crate::log::flush();
    frank_proc::process_groups::flush_records();
    frank_tools_lanes::msg::flush();
    command.exec()
}

/// The idle time the exec carried in, from `FRANK_DAEMON_IDLE_CARRY` as `<pid>:<ms>`.
/// Only the image of the same pid takes it: exec keeps the pid, and a copy inherited by a child
/// process has another one.
pub(crate) fn carry_from_env(value: Option<&str>, pid: u32) -> Duration {
    let Some((owner, ms)) = value.and_then(|value| value.split_once(':')) else {
        return Duration::ZERO;
    };
    match (owner.parse::<u32>(), ms.parse::<u64>()) {
        (Ok(owner), Ok(ms)) if owner == pid => Duration::from_millis(ms),
        _ => Duration::ZERO,
    }
}

/// The idle time this image was exec'd with, kept by `take_exec_carry`.
static EXEC_CARRY: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();

/// Takes `FRANK_DAEMON_IDLE_CARRY` and `FRANK_DAEMON_EXEC_CHILDREN` out of this process's
/// environment, keeps the idle time it carried and adopts the exec children for `group_reaper`.
/// Left in the environment the variables reached every child the daemon starts, so every
/// shell's `env` showed them (an earlier issue).
///
/// # Safety
///
/// Removing a variable is sound only while no other thread reads or writes the environment,
/// libc's `getenv` included. The caller must be the first statement of `main`, before the daemon
/// starts any thread.
pub unsafe fn take_exec_carry() {
    let value = std::env::var_os("FRANK_DAEMON_IDLE_CARRY");
    if value.is_some() {
        // SAFETY: the caller's contract above: no other thread exists yet.
        unsafe { std::env::remove_var("FRANK_DAEMON_IDLE_CARRY") };
    }
    let text = value.as_ref().and_then(|value| value.to_str());
    let _ = EXEC_CARRY.set(carry_from_env(text, std::process::id()));
    let listen = std::env::var_os(crate::transport::LISTEN_FD_ENV);
    if listen.is_some() {
        // SAFETY: the caller's contract above: no other thread exists yet.
        unsafe { std::env::remove_var(crate::transport::LISTEN_FD_ENV) };
    }
    let main_listen_fd = listen
        .as_ref()
        .and_then(|value| value.to_str())
        .and_then(|value| value.parse::<RawFd>().ok());
    if let Some(fd) = main_listen_fd {
        let _ = EXEC_LISTEN_FD.set(fd);
        crate::transport::reload_gate::restore_socket_name_from_args(fd);
    }
    let children = std::env::var_os("FRANK_DAEMON_EXEC_CHILDREN");
    if children.is_some() {
        // SAFETY: the caller's contract above: no other thread exists yet.
        unsafe { std::env::remove_var("FRANK_DAEMON_EXEC_CHILDREN") };
    }
    let pids = children
        .as_ref()
        .and_then(|value| value.to_str())
        .into_iter()
        .flat_map(|list| list.split(','))
        .filter_map(|item| item.parse::<i32>().ok());
    let relay_listeners = take_env_string(crate::transport::RELAY_LISTENERS_ENV);
    let relay_forwards = take_env_string(crate::transport::RELAY_FORWARDS_ENV);
    let mut relay_carry = crate::transport::RelayCarry::default();
    // Every raw fd claimed for a relay item belongs to exactly one owner in this image: seed the
    // claimed set with the main listen fd so no relay listener or lease can ever alias (and later
    // double-own or close) it. Runs single-threaded before startup, so rejected raw fds are closed
    // at most once and never a descriptor another item or the main listener owns.
    let mut claimed: BTreeSet<RawFd> = main_listen_fd
        .into_iter()
        .filter(|fd| *fd > libc::STDERR_FILENO)
        .collect();
    for item in relay_listeners.split(',').filter(|item| !item.is_empty()) {
        if let Some(listener) = parse_listener_item(item, &mut claimed) {
            if relay_carry.listeners.iter().any(|seen| seen.name == listener.name) {
                // SAFETY: `claim_fds` just gave us sole ownership of this distinct `fd`.
                unsafe { libc::close(listener.fd) };
                continue;
            }
            relay_carry.listeners.push(listener);
        }
    }
    for item in relay_forwards.split(',').filter(|item| !item.is_empty()) {
        if let Some(forward) = parse_forward_item(item, &mut claimed) {
            if relay_carry
                .forwards
                .iter()
                .any(|seen| seen.name == forward.name)
            {
                // SAFETY: two distinct descriptors (`lease_fd != stderr_fd`), neither shared with
                // any earlier item or the main listener, and neither stored in `relay_carry`.
                unsafe {
                    libc::close(forward.lease_fd);
                    libc::close(forward.stderr_fd);
                }
                continue;
            }
            relay_carry.forwards.push(forward);
        }
    }
    let _ = EXEC_RELAY_CARRY.set(relay_carry);
    crate::group_reaper::adopt_exec_children(pids);
}

/// Read and remove one carry environment variable before threads start.
fn take_env_string(key: &str) -> String {
    let value = std::env::var_os(key);
    if value.is_some() {
        // SAFETY: `take_exec_carry`'s caller contract: no other thread exists yet.
        unsafe { std::env::remove_var(key) };
    }
    value
        .and_then(|value| value.into_string().ok())
        .unwrap_or_default()
}

/// Claim `fds` for one relay carry item: every descriptor must be above stderr, open, and not
/// already claimed by the main listener or an earlier carry item. On success each gets close-on-exec
/// back on and is recorded in `claimed`. On failure closes nothing and returns false (the caller
/// closes the item's unclaimed descriptors once via `close_unclaimed`). Must run single-threaded.
fn claim_fds(fds: &[RawFd], claimed: &mut BTreeSet<RawFd>) -> bool {
    // SAFETY: fcntl(F_GETFD) only queries descriptor flags.
    let all_open = fds.iter().all(|&fd| {
        fd > libc::STDERR_FILENO
            && !claimed.contains(&fd)
            && (unsafe { libc::fcntl(fd, libc::F_GETFD) }) >= 0
    });
    if all_open
        && fds
            .iter()
            .all(|&fd| crate::transport::set_close_on_exec(fd, true).is_ok())
    {
        claimed.extend(fds.iter().copied());
        return true;
    }
    false
}

/// Close each open descriptor in `fds` above stderr that is not already claimed (deduplicated so
/// a repeated fd is closed once). Single-threaded startup only.
fn close_unclaimed(fds: &[RawFd], claimed: &BTreeSet<RawFd>) {
    for (index, &fd) in fds.iter().enumerate() {
        if fd > libc::STDERR_FILENO && !claimed.contains(&fd) && !fds[..index].contains(&fd) {
            // SAFETY: single-threaded startup, so closing an unclaimed fd cannot race another
            // thread opening a file into the same descriptor number.
            unsafe { libc::close(fd) };
        }
    }
}

/// Machine names in a carry list are `<name>:...` comma-separated: accept only the characters
/// `ForwardSpec` allows (`A-Za-z0-9._-`, not starting with `.`), which excludes `,`, `:`, `/` and
/// control characters so one item can never inject another item or traverse a socket path.
fn valid_carry_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn parse_listener_item(
    item: &str,
    claimed: &mut BTreeSet<RawFd>,
) -> Option<crate::transport::InheritedListener> {
    let parts: Vec<&str> = item.split(':').collect();
    if parts.len() != 4 {
        return None;
    }
    let name = parts[0];
    let fd = parts[1].parse::<RawFd>().ok();
    let dev = parts[2].parse::<u64>().ok();
    let ino = parts[3].parse::<u64>().ok();
    if let (Some(fd), Some(dev), Some(ino)) = (fd, dev, ino)
        && valid_carry_name(name)
        && claim_fds(&[fd], claimed)
    {
        return Some(crate::transport::InheritedListener {
            name: name.to_owned(),
            fd,
            dev,
            ino,
        });
    }
    if let Some(fd) = fd {
        close_unclaimed(&[fd], claimed);
    }
    None
}

fn parse_forward_item(
    item: &str,
    claimed: &mut BTreeSet<RawFd>,
) -> Option<crate::transport::InheritedForward> {
    let parts: Vec<&str> = item.split(':').collect();
    if parts.len() != 4 {
        return None;
    }
    let name = parts[0];
    let pid = parts[1].parse::<u32>().ok();
    let lease_fd = parts[2].parse::<RawFd>().ok();
    let stderr_fd = parts[3].parse::<RawFd>().ok();
    let fds: Vec<RawFd> = [lease_fd, stderr_fd].into_iter().flatten().collect();
    if let (Some(pid), Some(lease_fd), Some(stderr_fd)) = (pid, lease_fd, stderr_fd)
        && valid_carry_name(name)
        && pid > 1
        && pid <= libc::pid_t::MAX as u32
        && lease_fd != stderr_fd
        && claim_fds(&[lease_fd, stderr_fd], claimed)
    {
        return Some(crate::transport::InheritedForward {
            name: name.to_owned(),
            pid,
            lease_fd,
            stderr_fd,
        });
    }
    close_unclaimed(&fds, claimed);
    None
}

/// The relay descriptors `take_exec_carry` kept from a compatible previous image's exec.
static EXEC_RELAY_CARRY: std::sync::OnceLock<crate::transport::RelayCarry> =
    std::sync::OnceLock::new();

pub(crate) fn exec_relay_carry() -> crate::transport::RelayCarry {
    EXEC_RELAY_CARRY.get().cloned().unwrap_or_default()
}

/// The listening fd `take_exec_carry` kept from `FRANK_DAEMON_LISTEN_FD`, when a reload's previous image left one open.
static EXEC_LISTEN_FD: std::sync::OnceLock<RawFd> = std::sync::OnceLock::new();

pub(crate) fn exec_listen_fd() -> Option<RawFd> {
    EXEC_LISTEN_FD.get().copied()
}

/// The idle time `take_exec_carry` kept; zero when this image was not exec'd by a reload.
pub(crate) fn exec_carry() -> Duration {
    EXEC_CARRY.get().copied().unwrap_or(Duration::ZERO)
}

/// Appends this reload's row to `restarts.tsv`: time, why, old sha, new sha, turns cut[, caller].
/// The caller is sanitised here (tabs and newlines become spaces) so a wire caller can never add a column or a row; an empty caller writes the five-column row. A manual reload with a caller adds it as a sixth column, like a `stop` row: the reader (`daemon_restarts::durable`) takes the first five columns and ignores the rest. Called before the exec, so the row outlives the image it describes. The caller prints a failure and still execs.
pub(crate) fn append_restart(
    daemon: &Daemon,
    why: &str,
    new: &str,
    turns_cut: usize,
    caller: Option<&str>,
) -> std::io::Result<()> {
    let dir = daemon.paths().dir();
    let old = running_sha();
    let new = new.strip_suffix("-dirty").unwrap_or(new);
    let time = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    frank_rpc::daemon::restart_log::append(dir, &time, why, &old, &new, turns_cut, caller)
}

/// Writes the note a reattached chat prints, and prints it to the log. Skipped when the new
/// binary answers the version and sha this image already runs, so a touched but unchanged build
/// says nothing. A failure to write does not stop the exec: the reload proceeds and the next
/// start clears any stale note by its target sha.
fn write_reload_note(daemon: &Daemon, new_line: &str) {
    let Some((new_ver, new_sha)) = frank_update::update::parse_version_line(new_line) else {
        return;
    };
    let old = frank_rpc::daemon::build_id();
    let old_sha = old.sha.strip_suffix("-dirty").unwrap_or(old.sha);
    if old.version == new_ver && old_sha == new_sha {
        return;
    }
    let line = match daemon.reload_note.as_ref() {
        Some(source) => {
            frank_update::update::change_note(source, old_sha, &new_sha, old.version, &new_ver)
        }
        None => format!(
            "Frank updated {} ({}) → {} ({})",
            old.version, old_sha, new_ver, new_sha
        ),
    };
    if let Err(error) = frank_update::update::write_change_note(daemon.paths().dir(), &line) {
        eprintln!("frank-daemon: change note not written: {error}");
    }
    // Straight to the log sink, not the stderr pipe: the exec below can beat the relay thread.
    for note_line in line.lines() {
        let _ = crate::log::write_line(note_line);
    }
}

fn send_output_to_log(paths: &DaemonPaths) -> std::io::Result<()> {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log())?;
    for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        if unsafe { libc::dup2(log.as_raw_fd(), fd) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

