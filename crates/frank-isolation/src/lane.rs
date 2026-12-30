//! One isolation lane: allocate it, start a backend, run a child inside it, report what changed,
//! and tear it down. `frank task` is the only caller.

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use frank_proc::process_groups::{GroupGuard, Pgid, kill_group, new_session};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::signal::unix::{SignalKind, signal};

use crate::bounded::{BoundedBaseline, canonicalize_destination, record_bounded_baseline};
use crate::guest_markers::drop_guest_markers;
use crate::ownership::{self, OWNERSHIP_MARKER};
use crate::ssh::{RemoteChild, RemoteOutput, SshBackend, SshTransport};
use crate::{
    BackendKind, Baseline, ChangeKind, Diff, FileChange, IsoResult, auto_order, backend, baseline,
    diff_bounded_workspace, diff_since, resolve, start_bounded_workspace,
};
use frank_config::isolation::IsolationSettings;
use frank_fs::path_utils::expand_path;

/// A line on stdout. The reader can leave mid-run (`frank task ... | head`), and `println!` panics
/// on the closed pipe: the run then exits 101 with the lane still on disk and the child's exit
/// status lost. A closed pipe is the reader's choice, so the run goes on to its teardown and its
/// exit status; any other write failure becomes one error line.
fn write_out(line: fmt::Arguments<'_>) {
    let mut out = io::stdout().lock();
    if let Err(error) = writeln!(out, "{line}").and_then(|()| out.flush())
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        write_err(format_args!("frank: write stdout: {error}"));
    }
}

/// A line on stderr. It is the last place a failure can be reported, so a failed write is
/// dropped; `eprintln!` would panic on it as `println!` does.
fn write_err(line: fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr().lock(), "{line}");
}

macro_rules! say {
    ($($arg:tt)*) => { write_out(format_args!($($arg)*)) };
}

macro_rules! warn {
    ($($arg:tt)*) => { write_err(format_args!($($arg)*)) };
}

/// What `frank task` asked for. `command` wins over `message`.
#[derive(Debug)]
pub struct LaneRequest {
    /// Forced backend; `None` lets [`resolve`] pick.
    pub backend: Option<BackendKind>,
    pub keep: bool,
    pub bounded: bool,
    pub command: Vec<String>,
    pub message: Option<String>,
    /// `chat.exitSenderArgvMaxChars`. The lane crate has no settings store of its own.
    pub argv_max_chars: usize,
}

/// The line `frank task --isolation status` prints: the backend this host resolves to.
pub fn status(settings: &IsolationSettings) -> String {
    let resolution = resolve(settings, None);
    let mut line = format!("isolation: {}", resolution.kind);
    if resolution.fell_back {
        // `resolve` falls back from the configured backend, or from the head of `auto_order`
        // when the configuration is `auto`; name that one.
        let from = settings
            .backend
            .parse::<BackendKind>()
            .unwrap_or(auto_order()[0]);
        line.push_str(&format!(" (fell back from {from})"));
    }
    if resolution.candidates.len() > 1 {
        let names: Vec<String> = resolution
            .candidates
            .iter()
            .map(|k| k.to_string())
            .collect();
        line.push_str(&format!(" candidates: {}", names.join(", ")));
    }
    if let Some(reason) = &resolution.reason {
        line.push_str(&format!(" first unavailable: {reason}"));
    }
    line
}

/// Run one lane end to end. Errors print `frank: <error>` and exit 1; an unavailable backend
/// exits 2 before any child runs.
pub fn run(settings: &IsolationSettings, agent_dir: &Path, request: &LaneRequest) -> Result<u8> {
    match execute(settings, agent_dir, request) {
        Ok(code) => Ok(code),
        Err(error) => {
            warn!("frank: {error:#}");
            Ok(1)
        }
    }
}

fn execute(settings: &IsolationSettings, agent_dir: &Path, request: &LaneRequest) -> Result<u8> {
    // Read before the copy below: an install that renames a new `frank` over this binary while the
    // copy runs leaves `current_exe()` naming the unlinked file on Linux, and the message would run
    // that path.
    let exe = std::env::current_exe().ok();
    if request.bounded && request.backend == Some(BackendKind::Ssh) {
        warn!("frank: --bounded has no meaning for the ssh backend");
        return Ok(2);
    }
    let lower = std::env::current_dir()?.canonicalize()?;
    let root = lane_root(settings, agent_dir)?;
    // A lane root inside the source would copy into itself; a source inside the root would be
    // swept into the lane. Refuse both before anything is created.
    let root_resolved = canonicalize_destination(&root)?;
    if root_resolved.starts_with(&lower) || lower.starts_with(&root_resolved) {
        warn!(
            "frank: refusing isolation: lane root {} overlaps source {}",
            root.display(),
            lower.display()
        );
        return Ok(2);
    }
    std::fs::create_dir_all(&root)
        .with_context(|| format!("create lane root {}", root.display()))?;

    // `start` is the only probe: an unavailable backend fails its start, and the walk moves on.
    let mut reasons = Vec::new();
    let mut chosen = None;
    for kind in candidates(settings, request.backend, request.bounded) {
        let lane = root.join(format!(
            "lane-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |span| span.as_millis())
        ));
        match start(settings, kind, &lower, &lane, request.bounded) {
            Ok(()) => {
                chosen = Some((kind, lane));
                break;
            }
            Err(error) => {
                if let Err(discard_error) = discard(settings, kind, &lane, request.bounded) {
                    warn!("frank: {discard_error:#}");
                }
                if !error.is_unavailable() {
                    return Err(error.into());
                }
                reasons.push(format!("{kind} unavailable: {}", error.message()));
            }
        }
    }
    let Some((kind, lane)) = chosen else {
        warn!("isolation: {}", reasons.join("; "));
        return Ok(2);
    };
    say!("lane: {}", lane.display());
    // `start` builds the bounded copy instead of the backend's clone when `--bounded` is set,
    // so the backend that was probed is not the one that ran.
    if request.bounded {
        say!("isolation: bounded");
    } else {
        say!("isolation: {kind}");
    }

    let outcome = claim_and_run(settings, kind, &lower, &lane, request, exe.as_deref());
    let torn = if request.keep {
        say!("lane kept: {}", lane.display());
        Ok(())
    } else {
        teardown(settings, kind, &lane, request.bounded)
            .map(|()| say!("lane removed: {}", lane.display()))
    };
    match outcome {
        Ok(code) => {
            // A failed teardown is an error, but it must not hide the child's own exit status.
            if let Err(teardown_error) = torn {
                warn!("frank: {teardown_error:#}");
                if code == 0 {
                    return Ok(1);
                }
            }
            Ok(code)
        }
        Err(error) => {
            if let Err(teardown_error) = torn {
                warn!("frank: {teardown_error:#}");
            }
            Err(error)
        }
    }
}

/// Backends to try in order. A forced `--isolation` is the only candidate. Otherwise the configured
/// backend leads, then the host order, then the copy fallback. A bounded lane never uses SSH.
fn candidates(
    settings: &IsolationSettings,
    forced: Option<BackendKind>,
    bounded: bool,
) -> Vec<BackendKind> {
    if let Some(kind) = forced {
        return vec![kind];
    }
    let mut order: Vec<BackendKind> = settings
        .backend
        .parse::<BackendKind>()
        .into_iter()
        .collect();
    order.extend(auto_order().iter().copied());
    order.push(BackendKind::Rcopy);
    let mut seen = Vec::new();
    order.retain(|kind| {
        if (bounded && *kind == BackendKind::Ssh) || seen.contains(kind) {
            return false;
        }
        seen.push(*kind);
        true
    });
    order
}

/// Remove a lane whose start failed. A local lane is claimed before the guarded teardown. A
/// missing local lane still has its backend stopped, because a failed start can leave remote
/// state behind a local mirror that was never created; the guard inside `stop` refuses anything
/// not marked as ours.
fn discard(
    settings: &IsolationSettings,
    kind: BackendKind,
    lane: &Path,
    bounded: bool,
) -> Result<()> {
    if !lane.exists() {
        if !bounded && let Err(err) = backend(kind, settings).stop(lane) {
            warn!("frank: {:#}", anyhow::Error::from(err));
        }
        return Ok(());
    }
    ownership::claim_local(lane)?;
    teardown(settings, kind, lane, bounded)
}

fn start(
    settings: &IsolationSettings,
    kind: BackendKind,
    lower: &Path,
    lane: &Path,
    bounded: bool,
) -> IsoResult<()> {
    if bounded {
        start_bounded_workspace(lower, lane, &settings.bounded_excludes)?;
        Ok(())
    } else {
        backend(kind, settings).start(lower, lane)
    }
}

/// Stop the backend's lane state, then remove the local tree. Backends own state beyond the
/// directory (a ZFS clone dataset, a git worktree registration), so `remove_local` alone would
/// leak it. SSH's local mirror is what `remove_local` removes after the guest is gone. The
/// ownership guard runs first so a lane that is not ours is never stopped.
fn teardown(
    settings: &IsolationSettings,
    kind: BackendKind,
    lane: &Path,
    bounded: bool,
) -> Result<()> {
    if lane.exists() {
        ownership::guard_local(lane)?;
    }
    let stopped = if bounded {
        Ok(())
    } else {
        backend(kind, settings).stop(lane)
    };
    let removed = if lane.exists() {
        ownership::remove_local(lane)
    } else {
        Ok(())
    };
    match stopped {
        Ok(()) => Ok(removed?),
        Err(error) => {
            // The stop error is the one to report; a failed removal still has to surface.
            if let Err(removal) = removed {
                warn!("frank: {removal:#}");
            }
            Err(error.into())
        }
    }
}

fn claim_and_run(
    settings: &IsolationSettings,
    kind: BackendKind,
    lower: &Path,
    lane: &Path,
    request: &LaneRequest,
    exe: Option<&Path>,
) -> Result<u8> {
    ownership::claim_local(lane)?;
    let marker = lane.join(OWNERSHIP_MARKER);
    say!("seeded: {}", count_files(lane, &marker)?);

    let Some(argv) = workload(kind, request, exe) else {
        return Ok(0);
    };
    let copy = record_bounded_baseline(request.bounded, lane, &settings.bounded_excludes)?;
    if let Some(copy) = &copy {
        say!("{copy}");
    }
    let start = block_on(record_start(kind, lane, request.bounded))?;
    let code = if on_guest(kind, request) {
        match run_on_guest(settings, lane, &argv, request.argv_max_chars)? {
            GuestRun::Finished(code) => code,
            GuestRun::Cancelled(code) => return Ok(code),
        }
    } else {
        run_local(lane, &argv, request.argv_max_chars)?
    };
    let diff = block_on(capture_diff(
        settings,
        kind,
        lower,
        lane,
        copy,
        start.as_ref(),
    ))?;
    report(diff);
    Ok(code)
}

/// Bounded lanes are local copies whatever the backend, so only an unbounded SSH lane runs its
/// workload on the guest.
fn on_guest(kind: BackendKind, request: &LaneRequest) -> bool {
    kind == BackendKind::Ssh && !request.bounded
}

/// The argv to run in the lane, or `None` when neither a command nor a message was given. `exe` is
/// the binary the message runs, read at the start of `execute`.
fn workload(kind: BackendKind, request: &LaneRequest, exe: Option<&Path>) -> Option<Vec<String>> {
    if !request.command.is_empty() {
        return Some(request.command.clone());
    }
    let message = request.message.as_ref()?;
    if on_guest(kind, request) {
        return Some(vec!["sh".to_owned(), "-lc".to_owned(), message.clone()]);
    }
    let exe = exe?;
    Some(vec![
        exe.to_string_lossy().into_owned(),
        "-p".to_owned(),
        message.clone(),
    ])
}

fn run_local(lane: &Path, argv: &[String], argv_max: usize) -> Result<u8> {
    block_on(run_local_signalled(lane, argv, argv_max))
}

/// Restores the default stop disposition when the workload watch ends, so a later SIGHUP,
/// SIGINT, SIGQUIT or SIGTERM during diff and teardown is not swallowed by the recorder.
struct RestoreStop;

impl Drop for RestoreStop {
    fn drop(&mut self) {
        frank_proc::signal_sender::restore_default(&STOP_SIGNALS);
    }
}

/// A stop recorded before tokio's handler existed, or one that also killed the child so `select`
/// took the wait arm. None when nobody sent a stop.
fn recorded_stop(argv_max: usize) -> Option<(u8, String)> {
    if let Some(reason) = frank_proc::signal_sender::taken_reason(libc::SIGHUP, "SIGHUP", argv_max)
    {
        return Some((SIGHUP_EXIT, reason));
    }
    if let Some(reason) =
        frank_proc::signal_sender::taken_reason(libc::SIGQUIT, "SIGQUIT", argv_max)
    {
        return Some((SIGQUIT_EXIT, reason));
    }
    if let Some(reason) = frank_proc::signal_sender::taken_reason(libc::SIGINT, "SIGINT", argv_max)
    {
        return Some((SIGINT_EXIT, reason));
    }
    frank_proc::signal_sender::taken_reason(libc::SIGTERM, "SIGTERM", argv_max)
        .map(|reason| (SIGTERM_EXIT, reason))
}

/// The local workload and the process group it leads. Dropping the guard kills that group, so a
/// child the workload started does not survive the lane. `kill_on_drop` on the leader alone does
/// not: it signals one pid.
struct LocalWorkload {
    child: tokio::process::Child,
    pgid: Pgid,
    group: GroupGuard,
}

impl LocalWorkload {
    fn spawn(lane: &Path, argv: &[String]) -> Result<Self> {
        let mut spec = std::process::Command::new(&argv[0]);
        spec.args(&argv[1..]).current_dir(lane);
        // Own session, so the leader's pid is the process group `kill_group` reaches. Without
        // this the leader shares the caller's group and a group kill would hit `frank task`.
        let mut command = new_session(spec, 0, 0).with_context(|| format!("spawn {}", argv[0]))?;
        command.stdin(Stdio::null()).kill_on_drop(true);
        let child = command
            .spawn()
            .with_context(|| format!("spawn {}", argv[0]))?;
        let pgid = child
            .id()
            .and_then(Pgid::new)
            .context("the lane workload exited before it was tracked")?;
        let group = GroupGuard::track(pgid);
        Ok(Self { child, pgid, group })
    }

    /// End the workload. A pid kill leaves children the leader started; the group does not.
    fn end(&self) {
        // The guard stays armed until drop so a return that skips `end` still kills the group.
        let _ = &self.group;
        kill_group(self.pgid);
    }
}

async fn run_local_signalled(lane: &Path, argv: &[String], argv_max: usize) -> Result<u8> {
    // Same order as the chat: the recorder first, then tokio, which chains to it.
    frank_proc::signal_sender::install(&STOP_SIGNALS)?;
    let _restore = RestoreStop;
    let mut workload = LocalWorkload::spawn(lane, argv)?;
    let mut hangup = signal(SignalKind::hangup()).context("watch SIGHUP")?;
    let mut quit = signal(SignalKind::quit()).context("watch SIGQUIT")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("watch SIGINT")?;
    let mut terminate = signal(SignalKind::terminate()).context("watch SIGTERM")?;
    if let Some((code, reason)) = recorded_stop(argv_max) {
        workload.end();
        say!("exit: {reason}");
        return Ok(code);
    }
    tokio::select! {
        status = workload.child.wait() => {
            let status = status?;
            if status.code().is_none()
                && let Some((code, reason)) = recorded_stop(argv_max)
            {
                workload.end();
                say!("exit: {reason}");
                return Ok(code);
            }
            let code = status.code();
            say!(
                "exit: {}",
                code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
            );
            Ok(exit_byte(code))
        }
        _ = hangup.recv() => {
            workload.end();
            say!(
                "exit: {}",
                frank_proc::signal_sender::exit_reason(libc::SIGHUP, "SIGHUP", argv_max)
            );
            Ok(SIGHUP_EXIT)
        }
        _ = quit.recv() => {
            workload.end();
            say!(
                "exit: {}",
                frank_proc::signal_sender::exit_reason(libc::SIGQUIT, "SIGQUIT", argv_max)
            );
            Ok(SIGQUIT_EXIT)
        }
        _ = interrupt.recv() => {
            workload.end();
            say!("exit: {}", frank_proc::signal_sender::exit_reason(libc::SIGINT, "SIGINT", argv_max));
            Ok(SIGINT_EXIT)
        }
        _ = terminate.recv() => {
            workload.end();
            say!("exit: {}", frank_proc::signal_sender::exit_reason(libc::SIGTERM, "SIGTERM", argv_max));
            Ok(SIGTERM_EXIT)
        }
    }
}

/// How a guest workload ended: its own exit code, or the code `frank task` exits with after a
/// signal stopped it. A cancelled lane has nothing worth diffing.
enum GuestRun {
    Finished(u8),
    Cancelled(u8),
}

fn run_on_guest(
    settings: &IsolationSettings,
    lane: &Path,
    argv: &[String],
    argv_max: usize,
) -> Result<GuestRun> {
    let ssh = SshBackend::new(settings);
    let transport = ssh.transport()?;
    let remote_dir = ssh.lane_dir(lane)?;
    block_on(run_guest_workload(transport, &remote_dir, argv, argv_max))
}

/// The guest writes its pgid file just after `ssh` connects, so the first reads can miss it.
const PGID_POLLS: u32 = 40;
const PGID_POLL_INTERVAL: Duration = Duration::from_millis(100);
const SIGINT_EXIT: u8 = 130;
const SIGTERM_EXIT: u8 = 143;
const SIGHUP_EXIT: u8 = 129;
const SIGQUIT_EXIT: u8 = 131;
/// The stop signals a lane run handles; each ends the workload and then the lane is torn down.
/// The set matches the daemon's stop list in `crates/frank-daemon/src/signal_note.rs`.
const STOP_SIGNALS: [libc::c_int; 4] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];

/// Run `argv` in the guest lane and copy its output through. SIGHUP, SIGINT, SIGQUIT or SIGTERM
/// to `frank task` kills the guest process group and the local `ssh`, so teardown finds no live
/// workload. A run whose `ssh` ended with no exit marker also has its guest group killed. The pgid
/// and exit files sit beside the lane directory, outside the tree that `diff` pulls back. The exit
/// file is removed; the pgid file stays after a failed run or a run with no exit marker.
async fn run_guest_workload(
    transport: &SshTransport,
    remote_dir: &str,
    argv: &[String],
    argv_max: usize,
) -> Result<GuestRun> {
    frank_proc::signal_sender::install(&STOP_SIGNALS)?;
    let _restore = RestoreStop;
    let mut hangup = signal(SignalKind::hangup()).context("watch SIGHUP")?;
    let mut quit = signal(SignalKind::quit()).context("watch SIGQUIT")?;
    let mut interrupt = signal(SignalKind::interrupt()).context("watch SIGINT")?;
    let mut terminate = signal(SignalKind::terminate()).context("watch SIGTERM")?;
    let pgid_file = format!("{remote_dir}.pgid");
    let exit_file = format!("{remote_dir}.exit");
    let mut child = transport.spawn_workload(remote_dir, argv, &pgid_file, &exit_file)?;
    if let Some((code, reason)) = recorded_stop(argv_max) {
        say!("exit: {reason}");
        let _ = cancel_workload(&child, code).await?;
        return Ok(GuestRun::Cancelled(code));
    }
    let outcome = tokio::select! {
        output = drive_workload(&mut child) => output.map(Ok),
        _ = hangup.recv() => {
            say!(
                "exit: {}",
                frank_proc::signal_sender::exit_reason(libc::SIGHUP, "SIGHUP", argv_max)
            );
            cancel_workload(&child, SIGHUP_EXIT).await
        }
        _ = quit.recv() => {
            say!(
                "exit: {}",
                frank_proc::signal_sender::exit_reason(libc::SIGQUIT, "SIGQUIT", argv_max)
            );
            cancel_workload(&child, SIGQUIT_EXIT).await
        }
        _ = interrupt.recv() => {
            say!(
                "exit: {}",
                frank_proc::signal_sender::exit_reason(libc::SIGINT, "SIGINT", argv_max)
            );
            cancel_workload(&child, SIGINT_EXIT).await
        }
        _ = terminate.recv() => {
            say!(
                "exit: {}",
                frank_proc::signal_sender::exit_reason(libc::SIGTERM, "SIGTERM", argv_max)
            );
            cancel_workload(&child, SIGTERM_EXIT).await
        }
    };
    let incomplete = matches!(&outcome, Ok(Ok(output)) if !output.completed);
    let outcome = match outcome {
        Ok(output) if incomplete => child
            .cancel()
            .await
            .map(|()| output)
            .map_err(anyhow::Error::from),
        other => other,
    };
    // A failed run or one with no exit marker leaves the pgid file, so a later
    // cancel or a leak check can still find the guest process.
    let keep_pgid = incomplete || outcome.is_err();
    let cleaned = transport
        .raw(&drop_guest_markers(&pgid_file, &exit_file, keep_pgid))
        .await;
    let outcome = outcome?;
    cleaned?;
    match outcome {
        Ok(output) => {
            say!("exit: {}", output.status);
            Ok(GuestRun::Finished(if output.completed {
                exit_byte(Some(output.status))
            } else {
                1
            }))
        }
        Err(code) => Ok(GuestRun::Cancelled(code)),
    }
}

async fn cancel_workload(child: &RemoteChild, code: u8) -> Result<Result<RemoteOutput, u8>> {
    warn!("frank: signalled, stopping the guest workload");
    child.cancel().await?;
    Ok(Err(code))
}

async fn drive_workload(child: &mut RemoteChild) -> Result<RemoteOutput> {
    let mut pgid = None;
    for _ in 0..PGID_POLLS {
        pgid = child.guest_pgid().await;
        if pgid.is_some() {
            break;
        }
        tokio::time::sleep(PGID_POLL_INTERVAL).await;
    }
    match pgid {
        Some(pgid) => say!("pgid: {pgid}"),
        None => say!("pgid: none"),
    }
    let (Some(stdout), Some(stderr)) = (child.take_stdout(), child.take_stderr()) else {
        bail!("ssh workload did not expose piped output");
    };
    let stderr_pump = tokio::spawn(pump(stderr, tokio::io::stderr()));
    pump(stdout, tokio::io::stdout()).await?;
    stderr_pump.await.context("stderr copy task")??;
    Ok(child.wait().await?)
}

/// Copy the guest's output to `to`. A reader that has gone does not end the workload: the rest
/// is drained unread, so the guest never blocks on a full pipe and `child.wait()` still reads its
/// exit status.
async fn pump<R, W>(mut from: R, mut to: W) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let copied = tokio::io::copy(&mut from, &mut to).await;
    let flushed = match copied {
        Ok(_) => to.flush().await,
        Err(error) => Err(error),
    };
    match flushed {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            tokio::io::copy(&mut from, &mut tokio::io::sink())
                .await
                .map(drop)
        }
        other => other,
    }
}

/// What a local lane held when its workload started, so the report leaves out files the source
/// already had dirty. An SSH lane's tree changes on the guest and is pulled back by its backend's
/// own `diff`, and a bounded lane takes its own copy, so neither records one.
async fn record_start(kind: BackendKind, lane: &Path, bounded: bool) -> Result<Option<Baseline>> {
    if bounded || kind == BackendKind::Ssh {
        return Ok(None);
    }
    Ok(Some(baseline(lane).await?))
}

async fn capture_diff(
    settings: &IsolationSettings,
    kind: BackendKind,
    lower: &Path,
    lane: &Path,
    copy: Option<BoundedBaseline>,
    start: Option<&Baseline>,
) -> Result<Diff> {
    if let Some(copy) = copy {
        Ok(diff_bounded_workspace(copy, lane, &settings.bounded_excludes).await?)
    } else if let Some(start) = start {
        Ok(diff_since(lower, lane, start).await?)
    } else {
        Ok(backend(kind, settings).diff(lower, lane).await?)
    }
}

/// Drive `work` on a dedicated thread with its own current-thread runtime. The caller may
/// already be inside a runtime, where building one in place panics; `ssh::block_on_transport`
/// uses the same technique.
fn block_on<T: Send>(work: impl Future<Output = Result<T>> + Send) -> Result<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(move || -> Result<T> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("build isolation runtime")?;
                runtime.block_on(work)
            })
            .join()
            .unwrap_or_else(|_| Err(anyhow!("isolation runtime thread panicked")))
    })
}

/// Print the changes a workload made, leaving out the lane's own ownership marker.
fn report(diff: Diff) {
    let files: Vec<FileChange> = diff
        .files
        .into_iter()
        .filter(|file| file.path.as_path() != Path::new(OWNERSHIP_MARKER))
        .collect();
    let diff = Diff { files };
    if diff.is_empty() {
        say!("no changes");
        return;
    }
    for file in &diff.files {
        let op = match file.op {
            ChangeKind::Added => "added",
            ChangeKind::Modified => "modified",
            ChangeKind::Removed => "removed",
        };
        let note = if file.diff.is_none() {
            " (no diff)"
        } else {
            ""
        };
        say!("{op} {}{note}", file.path.display());
    }
    say!(
        "diff: {} files, {} bytes",
        diff.files.len(),
        diff.unified_text().len()
    );
}

/// Regular files under `dir`, not counting `marker` (the ownership marker at the lane root).
fn count_files(dir: &Path, marker: &Path) -> io::Result<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            count += count_files(&path, marker)?;
        } else if meta.is_file() && path.as_path() != marker {
            count += 1;
        }
    }
    Ok(count)
}

/// `isolation.laneRoot` with `~` expanded; a relative root is taken from the agent directory.
/// Without it, lanes live under `<agent_dir>/lanes`.
fn lane_root(settings: &IsolationSettings, agent_dir: &Path) -> Result<PathBuf> {
    match settings
        .lane_root
        .as_deref()
        .filter(|root| !root.is_empty())
    {
        None => Ok(agent_dir.join("lanes")),
        Some(root) => {
            let path = expand_path(root)?;
            Ok(if path.is_absolute() {
                path
            } else {
                agent_dir.join(path)
            })
        }
    }
}

/// A child's exit status as this process's exit code; a signal or an out-of-range value is 1.
fn exit_byte(code: Option<i32>) -> u8 {
    code.and_then(|c| u8::try_from(c).ok()).unwrap_or(1)
}
