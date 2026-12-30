//! Stall sampler: a std thread writes a stack sample of this daemon under `daemon.dir` when the
//! serve loop stops making progress, or when a client-bounded request stays unanswered. The monitor
//! is not the serve thread, because a blocked serve thread cannot report its own stall. A stall
//! episode gives one sample: the episode ends at the first poll that finds no stall, or when its cause changes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use frank_settings::daemon::DaemonSettings;
use frank_rpc::commands::entries::Op;
use frank_rpc::host::waits_for_its_work;

/// Requests the serve path has read and not yet answered, keyed by sequence number.
static IN_FLIGHT: Mutex<BTreeMap<u64, (Instant, &'static str)>> = Mutex::new(BTreeMap::new());
static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);
/// The last heartbeat tick. The serve loop stamps it, so a stale beat means the loop is not running.
static BEAT: Mutex<Option<Instant>> = Mutex::new(None);

/// Marks a request the serve path is about to answer. `None` for a request that is long by design,
/// so its wait is not a stall: a bounded-by-nobody `rpc` (`waits_for_its_work`), a lane follow
/// (`frank-rpc` `lane_client::follow` sends it with no deadline), a lane revive or a spawn (each
/// waits for its lanes to start), or a lane move (it waits for the old run to end and the new one to
/// start). `Op::Open` and `Op::Attach` are bounded by the client's
/// `rpc.callTimeoutSecs`, so they are marked like any other request.
pub fn begin(op: &Op) -> InFlight {
    if waits_for_its_work(op)
        || matches!(
            op,
            Op::LaneFollow(_) | Op::LaneRevive(_) | Op::SpawnLane(_) | Op::LaneMove(_)
        )
    {
        return InFlight(None);
    }
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    IN_FLIGHT
        .lock()
        .expect("stall in-flight lock")
        .insert(seq, (Instant::now(), op.name()));
    InFlight(Some(seq))
}

/// The in-flight mark of one request. `answered` clears it once the reply is out; the drop clears
/// it too, for an error, a break or a panic unwinding the connection task.
pub struct InFlight(Option<u64>);

impl InFlight {
    /// Clears the mark once the reply is out. What follows is the daemon's own work, not a wait for
    /// the answer, so it is not a stall; a reload keeps its mark until its decision resolves.
    pub fn answered(&mut self) {
        if let Some(seq) = self.0.take() {
            IN_FLIGHT.lock().expect("stall in-flight lock").remove(&seq);
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.answered();
    }
}

/// Stamps a heartbeat tick.
pub fn beat() {
    *BEAT.lock().expect("stall beat lock") = Some(Instant::now());
}

/// Starts the monitor thread. A `stallDeadlineSecs` of 0 starts none.
pub fn start(dir: PathBuf, s: &DaemonSettings) -> std::io::Result<()> {
    if s.stall_deadline_secs == 0 {
        return Ok(());
    }
    let settings = s.clone();
    std::thread::Builder::new()
        .name("daemon-stall".to_owned())
        .spawn(move || monitor(&dir, &settings))?;
    Ok(())
}

/// The cause of a stall. An episode is one cause: a request held past the deadline, then the heartbeat
/// also going stale, is two episodes, because the runtime stopped making progress only in the second.
#[derive(PartialEq, Clone, Copy)]
enum Cause {
    Heartbeat,
    Request,
}

fn monitor(dir: &Path, s: &DaemonSettings) {
    let deadline = Duration::from_secs(s.stall_deadline_secs);
    let mut episode = None;
    loop {
        std::thread::sleep(deadline);
        match find_stall(deadline) {
            Some((cause, reason)) if episode != Some(cause) => {
                episode = Some(cause);
                sample(dir, s, &reason);
            }
            Some(_) => {}
            None => episode = None,
        }
    }
}

/// Why the serve path is stalled, if it is. The heartbeat comes first: a runtime that makes no
/// progress is the stall, whatever request it holds. Then the oldest request past the deadline.
fn find_stall(deadline: Duration) -> Option<(Cause, String)> {
    let now = Instant::now();
    if let Some(at) = *BEAT.lock().expect("stall beat lock") {
        let age = now.duration_since(at);
        if age > deadline {
            return Some((
                Cause::Heartbeat,
                format!(
                    "runtime made no progress for {}s (no heartbeat)",
                    age.as_secs()
                ),
            ));
        }
    }
    let (at, op) = IN_FLIGHT
        .lock()
        .expect("stall in-flight lock")
        .first_key_value()
        .map(|(_, (at, op))| (*at, *op))?;
    let age = now.duration_since(at);
    (age > deadline).then(|| {
        (
            Cause::Request,
            format!("{op} request unanswered for {}s", age.as_secs()),
        )
    })
}

fn sample(dir: &Path, s: &DaemonSettings, reason: &str) {
    let pid = std::process::id();
    let path = dir.join(format!(
        "stall-{}-{pid}.txt",
        Utc::now().format("%Y%m%dT%H%M%S%3fZ")
    ));
    sweep_temp(dir);
    let outcome = run_sampler(s, pid, &path);
    let detail = match outcome {
        Ok(out) if out.status.success() && path.exists() => {
            crate::log::line(&format!(
                "frank-daemon: stall sample {} ({reason})",
                path.display()
            ));
            prune(dir, &path, s.stall_samples_kept);
            return;
        }
        Ok(out) if out.status.success() => format!("no file at {}", path.display()),
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stderr = stderr.trim();
            if stderr.is_empty() {
                out.status.to_string()
            } else {
                stderr.to_owned()
            }
        }
        Err(error) => error.to_string(),
    };
    crate::log::line(&format!(
        "frank-daemon: stall detected ({reason}); {} wrote no sample: {detail}",
        tool(s)
    ));
}

/// The platform's sampler when `daemon.stallSampleTool` is empty.
#[cfg(target_os = "linux")]
const PLATFORM_TOOL: &str = "gdb";
#[cfg(not(target_os = "linux"))]
const PLATFORM_TOOL: &str = "sample";

fn tool(s: &DaemonSettings) -> &str {
    if s.stall_sample_tool.is_empty() {
        PLATFORM_TOOL
    } else {
        &s.stall_sample_tool
    }
}

/// The bound a sampler runs under: `daemon.stallSampleTimeoutSecs`, or `daemon.stallDeadlineSecs` when 0.
fn sample_bound(s: &DaemonSettings) -> u64 {
    match s.stall_sample_timeout_secs {
        0 => s.stall_deadline_secs,
        secs => secs,
    }
}

/// Starts the external watchdog process that kills `pid` at `bound` seconds. A sampler that stops this
/// daemon's threads stops this monitor thread too, so a timer here cannot fire during a hang; the
/// watchdog is a separate process that can, and its kill ends a hung `sample`.
#[cfg(not(target_os = "linux"))]
fn start_watchdog(pid: u32, bound: u64) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    Command::new("sh")
        .args(["-c", "sleep \"$1\"; kill -KILL \"$2\"", "stall-watchdog"])
        .arg(bound.to_string())
        .arg(pid.to_string())
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// Kills the watchdog's process group, its sleep included. ESRCH means the watchdog already fired and exited.
#[cfg(not(target_os = "linux"))]
fn stop_watchdog(mut watchdog: std::process::Child) -> std::io::Result<()> {
    // SAFETY: the group is the watchdog's own process group, made by `process_group(0)` above.
    unsafe { libc::kill(-(watchdog.id() as libc::pid_t), libc::SIGKILL) };
    watchdog.wait()?;
    Ok(())
}

/// The Linux watchdog, run as `sh -c <script> stall-watchdog <bound> <gdb pid> <daemon pid>`. It kills gdb's
/// process group at the bound and ends once gdb is gone or a zombie, however it ended. A gdb killed mid-attach
/// can leave every daemon thread group-stopped, so it then sends the daemon SIGCONT, unless its pid now has
/// another start time. A daemon a user stopped beforehand takes no sample, because this monitor thread is
/// stopped with it; so the watchdog does not read the state, which gdb's own stop could already have changed.
#[cfg(target_os = "linux")]
const WATCHDOG: &str = r#"
stat_of() { IFS= read -r l < "/proc/$1/stat" || return 1; set -- ${l##*') '}; state=$1; start=${20}; }
centis() { read -r up _ < /proc/uptime; t=${up%.*}${up#*.}; }
stat_of "$3" || exit 0; daemon=$start
centis; end=$((t + $1 * 100))
if stat_of "$2"; then
  gdb=$start
  while stat_of "$2" && [ "$start" = "$gdb" ] && [ "$state" != Z ]; do
    centis
    [ "$t" -gt "$end" ] && kill -s KILL -- -"$2"
    sleep 0.05
  done
fi
if stat_of "$3" && [ "$start" = "$daemon" ]; then kill -s CONT "$3"; fi
"#;

/// Starts the external watchdog process over `gdb`. gdb stops every daemon thread, this monitor thread
/// included, so only a separate process can end a hung gdb and resume the daemon. It exits by itself and
/// is never killed: a pending SIGSTOP could stop the daemon after its watchdog was gone.
#[cfg(target_os = "linux")]
fn start_watchdog(gdb: u32, bound: u64) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    Command::new("sh")
        .args(["-c", WATCHDOG, "stall-watchdog"])
        .arg(bound.to_string())
        .arg(gdb.to_string())
        .arg(std::process::id().to_string())
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// True only for the watchdog's kill at or after `bound`; another SIGKILL (the OOM killer) is not a timeout.
fn killed_at_bound(status: &std::process::ExitStatus, started: Instant, bound: u64) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal() == Some(libc::SIGKILL) && started.elapsed() >= Duration::from_secs(bound)
}

/// Runs macOS `sample` on this process. It writes the file itself, called as `<tool> <pid> <secs> -file <path>`.
/// Its stderr goes to a file, not a pipe: the tool suspends this daemon's threads while sampling, this monitor
/// thread included, so nothing drains a pipe then. It runs under `daemon.stallSampleTimeoutSecs`
/// (0: `daemon.stallDeadlineSecs`) behind the external watchdog, so a hung sampler cannot wedge the monitor.
#[cfg(not(target_os = "linux"))]
fn run_sampler(s: &DaemonSettings, pid: u32, path: &Path) -> std::io::Result<Output> {
    use std::process::Stdio;
    let errors = path.with_extension("err");
    let spawned = Command::new(tool(s))
        .arg(pid.to_string())
        .arg(s.stall_sample_secs.to_string())
        .arg("-file")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&errors)?))
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            std::fs::remove_file(&errors).ok();
            return Err(error);
        }
    };
    let bound = sample_bound(s);
    let started = Instant::now();
    let watchdog = match start_watchdog(child.id(), bound) {
        Ok(watchdog) => watchdog,
        Err(error) => {
            // Without the watchdog the sampler would run unbounded, so it does not run.
            let _ = child.kill();
            let _ = child.wait();
            std::fs::remove_file(&errors).ok();
            return Err(error);
        }
    };
    let status = child.wait();
    if status.is_err() {
        // SAFETY: sample is this process's own child; a bare-pid kill ends it and we reap it below.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGKILL) };
        let _ = child.wait();
    }
    stop_watchdog(watchdog)?;
    let stderr = std::fs::read(&errors).unwrap_or_default();
    std::fs::remove_file(&errors).ok();
    let status = status?;
    if killed_at_bound(&status, started, bound) {
        std::fs::remove_file(path).ok();
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!(
                "sample timed out: {} did not finish within {bound}s and was killed",
                tool(s)
            ),
        ));
    }
    Ok(Output {
        status,
        stdout: Vec::new(),
        stderr,
    })
}

/// Runs gdb on this process: `gdb -p <pid> -batch -ex "thread apply all bt" -ex detach`. Its stdout is the
/// sample, written to `path` only when gdb succeeds, so a failed attach leaves no file for doctor to find.
/// gdb samples once, so `daemon.stallSampleSecs` does not apply.
#[cfg(target_os = "linux")]
fn run_sampler(s: &DaemonSettings, pid: u32, path: &Path) -> std::io::Result<Output> {
    check_thread_limit(s.stall_sample_max_threads)?;
    let partial = path.with_extension("partial");
    let errors = path.with_extension("err");
    let taken = gdb_into(s, pid, &partial, &errors)
        .and_then(|status| Ok((status, std::fs::read(&errors)?)));
    std::fs::remove_file(&errors).ok();
    let (status, stderr) = match taken {
        Ok(taken) => taken,
        Err(error) => {
            std::fs::remove_file(&partial).ok();
            return Err(error);
        }
    };
    if status.success() {
        if let Err(error) = std::fs::rename(&partial, path) {
            std::fs::remove_file(&partial).ok();
            return Err(error);
        }
    } else {
        std::fs::remove_file(&partial).ok();
    }
    Ok(Output {
        status,
        stdout: Vec::new(),
        stderr,
    })
}

/// Refuses a sample of a daemon with more than `daemon.stallSampleMaxThreads` threads (0: no limit).
#[cfg(target_os = "linux")]
fn check_thread_limit(limit: u64) -> std::io::Result<()> {
    if limit == 0 {
        return Ok(());
    }
    let status = std::fs::read_to_string("/proc/self/status")?;
    let threads: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|count| count.trim().parse().ok())
        .ok_or_else(|| std::io::Error::other("no thread count in /proc/self/status"))?;
    if threads > limit {
        return Err(std::io::Error::other(format!(
            "{threads} threads is over daemon.stallSampleMaxThreads ({limit})"
        )));
    }
    Ok(())
}

/// Runs gdb with its output in files, not pipes. This thread is a thread of the process gdb stops to attach,
/// so nothing can drain a pipe while gdb runs, and a sample past the pipe buffer would block gdb mid-write.
/// The caller removes the files when this fails.
///
/// gdb stops this daemon while it attaches, so a gdb that never returns would hold the daemon stopped
/// for good. It runs under `daemon.stallSampleTimeoutSecs` (0: `daemon.stallDeadlineSecs`); past that a
/// watchdog process kills it and the sample fails with a timeout. The kill alone can leave the daemon
/// stopped; the watchdog's SIGCONT resumes it. `DEBUGINFOD_URLS` is empty, so gdb makes no network lookup
/// for symbols.
#[cfg(target_os = "linux")]
fn gdb_into(
    s: &DaemonSettings,
    pid: u32,
    partial: &Path,
    errors: &Path,
) -> std::io::Result<std::process::ExitStatus> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let mut child = Command::new(tool(s))
        .args([
            "-p",
            &pid.to_string(),
            "-batch",
            "-ex",
            "thread apply all bt",
            "-ex",
            "detach",
        ])
        .env("DEBUGINFOD_URLS", "")
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::fs::File::create(partial)?))
        .stderr(Stdio::from(std::fs::File::create(errors)?))
        .spawn()?;
    let bound = sample_bound(s);
    // gdb stops every thread of this daemon while it attaches, this sampler thread included, so a timer on
    // this thread cannot fire during a hang. The watchdog is a separate process that kills gdb at the bound.
    // A killed gdb can leave the daemon stopped; the watchdog's SIGCONT resumes it. It starts before the
    // permission below, so no attach can succeed without it.
    let started = Instant::now();
    let mut watchdog = match start_watchdog(child.id(), bound) {
        Ok(watchdog) => watchdog,
        Err(error) => {
            // Without the watchdog gdb would run unbounded, so it does not run.
            let _ = child.kill();
            child.wait()?;
            return Err(error);
        }
    };
    // Yama's ptrace_scope 1 lets a process trace only its own descendants, and gdb is this daemon's
    // child, so the daemon names gdb as its permitted tracer before gdb attaches.
    // SAFETY: PR_SET_PTRACER only records which process may trace this one.
    unsafe { libc::prctl(libc::PR_SET_PTRACER, child.id() as libc::c_ulong) };
    let status = child.wait();
    // A failed wait leaves gdb unaccounted for: kill and reap it here, so it cannot run unbounded.
    if status.is_err() {
        // SAFETY: gdb is this process's own child in its own process group, made by `process_group(0)` above.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
        let _ = child.wait();
    }
    // The watchdog ends by itself once gdb has; killing it could lose its SIGCONT.
    watchdog.wait()?;
    let status = status?;
    // Only a kill at or after the bound is the watchdog's; another SIGKILL (the OOM killer) is not a timeout.
    if killed_at_bound(&status, started, bound) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("sample timed out: gdb did not finish within {bound}s and was killed"),
        ));
    }
    Ok(status)
}

/// Removes the `.partial` and `.err` files that a sampler left when the daemon stopped mid-sample. Called
/// before each sample, when no sampler of this daemon is running, so every such file is an orphan.
fn sweep_temp(dir: &Path) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            crate::log::line(&format!(
                "frank-daemon: stall temp files not swept: read {}: {error}",
                dir.display()
            ));
            return;
        }
    };
    let orphan = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("stall-") && (name.ends_with(".partial") || name.ends_with(".err"))
            })
    };
    for path in entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| orphan(path))
    {
        if let Err(error) = std::fs::remove_file(&path) {
            crate::log::line(&format!(
                "frank-daemon: stall temp file not removed: {}: {error}",
                path.display()
            ));
        }
    }
}

/// Keeps `written`, the sample just taken, and the newest `keep - 1` others in `dir`; removes the
/// rest, oldest first. `written` is kept by path, not by name order, so a file whose name sorts later
/// (a clock stepped back, a copied sample) cannot take its place.
fn prune(dir: &Path, written: &Path, keep: usize) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            crate::log::line(&format!(
                "frank-daemon: stall files not pruned: read {}: {error}",
                dir.display()
            ));
            return;
        }
    };
    let mut samples = Vec::new();
    for entry in entries {
        match entry {
            Ok(entry) => samples.push(entry.path()),
            Err(error) => crate::log::line(&format!(
                "frank-daemon: stall files not pruned: list {}: {error}",
                dir.display()
            )),
        }
    }
    samples.retain(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("stall-") && name.ends_with(".txt"))
    });
    samples.retain(|path| path != written);
    samples.sort();
    let excess = samples.len().saturating_sub(keep.saturating_sub(1));
    for path in &samples[..excess] {
        if let Err(error) = std::fs::remove_file(path) {
            crate::log::line(&format!(
                "frank-daemon: stall files not pruned: remove {}: {error}",
                path.display()
            ));
        }
    }
}

// Source: crates/frank-daemon/src/stall_sample.rs at cd5a1377ec8
