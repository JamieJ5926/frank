//! `frank bench`: one rerunnable wall-time measurement of every part of Frank on the binary that
//! runs it. Each slice module owns one group of parts and returns typed rows. This module owns the
//! row shape, the timing helpers, the table, the JSON, and the trend file.

mod attach;
mod landing;
mod report;
mod rivals;
mod sessions;
mod startup;
mod toggles;
mod tools;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use frank_runtime::runtime::setup::Setup;
use frank_settings::bench::BenchSettings;
use frank_settings::daemon::DaemonSettings;
use serde::Serialize;

pub use report::{Report, append_tsv, table_text};

/// The #126 table's groups, in print order. Every row belongs to exactly one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Part {
    Startup,
    Prompt,
    ModelCalls,
    Tools,
    Subagents,
    Sessions,
    Tui,
    DaemonRpc,
    BuildLanding,
    Rivals,
    Toggles,
}

impl Part {
    pub const fn label(self) -> &'static str {
        match self {
            Part::Startup => "start-up",
            Part::Prompt => "prompt",
            Part::ModelCalls => "model calls",
            Part::Tools => "tools",
            Part::Subagents => "subagents",
            Part::Sessions => "sessions",
            Part::Tui => "tui",
            Part::DaemonRpc => "daemon/rpc",
            Part::BuildLanding => "build/landing",
            Part::Rivals => "rivals",
            Part::Toggles => "toggles",
        }
    }
}

/// What a row's number counts. Only `Ms` rows are ranked by "slowest".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Unit {
    Ms,
    TokPerSec,
    Percent,
    Mib,
}

impl Unit {
    pub const fn label(self) -> &'static str {
        match self {
            Unit::Ms => "ms",
            Unit::TokPerSec => "tok/s",
            Unit::Percent => "%cpu",
            Unit::Mib => "MiB",
        }
    }
}

/// One measured number. `value` is the median of `samples` runs. `limiter` names what bounds the
/// number (explain-the-number): the thing that would have to change to make it smaller.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub part: Part,
    pub name: String,
    pub unit: Unit,
    pub value: f64,
    pub min: f64,
    pub max: f64,
    pub samples: usize,
    pub limiter: String,
}

impl Row {
    /// A row from repeated samples, taking min, median and max.
    pub fn from_samples(
        part: Part,
        name: impl Into<String>,
        unit: Unit,
        mut samples: Vec<f64>,
        limiter: impl Into<String>,
    ) -> Self {
        samples.sort_by(f64::total_cmp);
        let n = samples.len();
        let (min, max) = (
            samples.first().copied().unwrap_or(0.0),
            samples.last().copied().unwrap_or(0.0),
        );
        let value = match n {
            0 => 0.0,
            _ if n % 2 == 1 => samples[n / 2],
            _ => f64::midpoint(samples[n / 2 - 1], samples[n / 2]),
        };
        Self {
            part,
            name: name.into(),
            unit,
            value,
            min,
            max,
            samples: n,
            limiter: limiter.into(),
        }
    }

    /// A part that could not be measured here. Recorded, never dropped, so a table never hides a gap.
    pub fn skipped(part: Part, name: impl Into<String>, why: impl Into<String>) -> Self {
        Self {
            part,
            name: name.into(),
            unit: Unit::Ms,
            value: f64::NAN,
            min: f64::NAN,
            max: f64::NAN,
            samples: 0,
            limiter: format!("not measured: {}", why.into()),
        }
    }
}

/// What every slice measures against. Slices never write outside `scratch` and never touch the
/// shared daemon: they run `binary` with `FRANK_CODING_AGENT_DIR` pointed into `scratch`.
pub struct Ctx {
    /// The binary under test: the one running `frank bench`.
    pub binary: PathBuf,
    /// The user's real agent dir. Read only, for metrics history and the trend file.
    pub agent_dir: PathBuf,
    /// A fresh directory owned by this run, removed afterwards.
    pub scratch: PathBuf,
    /// The checkout the build and landing parts measure, when the caller is inside one.
    pub repo: Option<PathBuf>,
    /// The directory of the landing record `gate.landingsFile` names, which holds `gate-steps.tsv` beside it. `LAND_GATE_STEPS` still overrides the steps file.
    pub landings_dir: Option<PathBuf>,
    /// Samples per timed command.
    pub runs: usize,
}

impl Ctx {
    /// Wall time of one run of `frank <args>` with the scratch agent dir, stdout and stderr discarded.
    pub fn time_frank(&self, args: &[&str]) -> anyhow::Result<Duration> {
        let mut command = Command::new(&self.binary);
        command
            .args(args)
            .env("FRANK_CODING_AGENT_DIR", &self.scratch)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        time_status(&mut command)
    }

    /// `runs` samples of `time_frank`, in milliseconds.
    pub fn sample_frank(&self, args: &[&str]) -> anyhow::Result<Vec<f64>> {
        (0..self.runs)
            .map(|_| self.time_frank(args).map(ms))
            .collect()
    }
}

/// Wall time of a spawned command, spawn to exit. Fails when it cannot spawn or exits nonzero.
pub fn time_status(command: &mut Command) -> anyhow::Result<Duration> {
    let start = Instant::now();
    let status = command.status()?;
    exit_ok(command, start, status)
}

/// `time_status` for a rival child, which the stop watcher ends with its process group. Same wall time
/// and exit check, so a measured rival run is timed the same way whether or not it is registered.
pub(super) fn time_group(command: &mut Command) -> anyhow::Result<Duration> {
    let start = Instant::now();
    let mut child = spawn_group(command)?;
    let pid = child.id();
    let waited = child.wait();
    forget_group(pid);
    exit_ok(command, start, waited?)
}

/// The elapsed time when `status` is a success. The program and args name the failure; the command's
/// Debug would embed its environment.
fn exit_ok(command: &Command, start: Instant, status: std::process::ExitStatus) -> anyhow::Result<Duration> {
    let elapsed = start.elapsed();
    anyhow::ensure!(
        status.success(),
        "{} {:?} exited with {status}",
        command.get_program().to_string_lossy(),
        command.get_args().collect::<Vec<_>>()
    );
    Ok(elapsed)
}

pub fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// One slice module: the parts it owns and the function that measures them.
struct Slice {
    parts: &'static [Part],
    measure: fn(&Ctx) -> Vec<Row>,
}

pub struct Request {
    pub runs: usize,
    pub json: bool,
    /// Only these parts, in table order. Empty means all.
    pub only: Vec<Part>,
    /// Do not append a trend row.
    pub no_tsv: bool,
    pub repo: Option<PathBuf>,
}

/// Runs the slices against the running binary, prints the table or JSON, appends the trend row.
pub fn run(request: &Request, trust_override: Option<bool>) -> anyhow::Result<()> {
    let setup = Setup::load(trust_override)?;
    let load1 = frank_loadbalance::local::load_average();
    sweep_dead_scratch();
    let scratch = tempfile::Builder::new()
        .prefix(&format!("frank-bench-{}-", std::process::id()))
        .tempdir()?;
    let ctx = Ctx {
        binary: std::env::current_exe()?,
        agent_dir: setup.agent_dir.clone(),
        scratch: scratch.path().to_owned(),
        repo: request.repo.clone().or_else(|| repo_root(Path::new("."))),
        landings_dir: frank_chat::app::sidebar_feed::gates::resolve(
            &setup.agent_dir,
            &setup
                .loaded
                .settings
                .get::<frank_settings::gate::GateSettings>()
                .landings_file,
        )
        .and_then(|file| file.parent().map(Path::to_path_buf)),
        runs: request.runs.max(1),
    };
    track_agent_dir(&ctx.scratch);
    let start_timeout = setup
        .global_only
        .settings
        .get::<DaemonSettings>()
        .start_timeout_ms;
    let bench_settings = setup.global_only.settings.get::<BenchSettings>();
    watch_stop(
        ctx.binary.clone(),
        Duration::from_millis(start_timeout),
        Duration::from_millis(bench_settings.stop_poll_ms),
        Duration::from_secs(bench_settings.stop_limit_secs),
    );
    install_stop_handlers()?;
    let wanted = |parts: &[Part]| {
        request.only.is_empty() || parts.iter().any(|part| request.only.contains(part))
    };
    let slices = [
        Slice {
            parts: &[Part::Startup, Part::Prompt, Part::DaemonRpc],
            measure: startup::measure,
        },
        Slice {
            parts: &[Part::ModelCalls, Part::Sessions, Part::Tui],
            measure: sessions::measure,
        },
        Slice {
            parts: &[Part::ModelCalls, Part::Tools, Part::Subagents],
            measure: tools::measure,
        },
        Slice {
            parts: &[Part::Tui, Part::DaemonRpc],
            measure: attach::measure,
        },
        Slice {
            parts: &[Part::BuildLanding],
            measure: landing::measure,
        },
        Slice {
            parts: &[Part::Rivals],
            measure: rivals::measure,
        },
        Slice {
            parts: &[Part::Toggles],
            measure: toggles::measure,
        },
    ];
    // The slices block on their own runtimes, which a thread already driving the caller's runtime forbids.
    let mut rows = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                slices
                    .iter()
                    .filter(|slice| wanted(slice.parts))
                    .flat_map(|slice| (slice.measure)(&ctx))
                    .collect::<Vec<_>>()
            })
            .join()
    })
    .map_err(|_| anyhow::anyhow!("a bench slice panicked"))?;
    if !request.only.is_empty() {
        rows.retain(|row| request.only.contains(&row.part));
    }
    rows.sort_by_key(|row| row.part);
    let report = Report::new(&ctx, rows, load1);
    if !request.no_tsv {
        append_tsv(&ctx.agent_dir, &report)?;
    }
    print!(
        "{}",
        if request.json {
            report.json_text()
        } else {
            table_text(&report)
        }
    );
    Ok(())
}

fn repo_root(from: &Path) -> Option<PathBuf> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(from)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// Removes the scratch dirs of bench runs that died without dropping theirs (a kill or Ctrl-C),
/// found by the pid in the name.
fn sweep_dead_scratch() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.strip_prefix("frank-bench-"))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<i32>().ok())
        else {
            continue;
        };
        // SAFETY: signal 0 only tests whether the pid exists.
        let alive = unsafe { libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if !alive {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Every scratch agent dir a bench child may start a daemon in: the scratch root, and each slice's
/// agent dir under it. A stop signal stops the daemon in each one.
static AGENT_DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Process groups of the rival children a slice runs, each led by its child. A stop signal ends them with
/// the children they spawned: the rival's stub carries the prompt in its argv and outlives a bench that is stopped.
static RIVAL_GROUPS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// Spawns a rival child in its own process group and records the group until `forget_group`.
pub(super) fn spawn_group(command: &mut Command) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    let child = command.process_group(0).spawn()?;
    let group = child.id() as i32;
    RIVAL_GROUPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(group);
    // If the stop is already in, the watcher's copy of the list may predate this record, so end the group
    // here. If it is not in yet, the watcher reads the list only after it reads the stop, which is after this record.
    if STOP_SIGNAL.load(Ordering::SeqCst) != 0 {
        // SAFETY: a negative pid names only the group this call made for the child above.
        unsafe { libc::kill(-group, libc::SIGTERM) };
    }
    Ok(child)
}

/// Drops the group led by `pid` once its child is reaped.
pub(super) fn forget_group(pid: u32) {
    RIVAL_GROUPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|group| *group != pid as i32);
}

/// SIGTERM to every rival group still recorded, the same stop a shell gives a job.
fn end_rival_groups() {
    // Signalled under the lock, so each group named is one `forget_group` has not dropped.
    let groups = RIVAL_GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
    for group in groups.iter() {
        // SAFETY: a negative pid names only the process group that `spawn_group` made for this child.
        unsafe { libc::kill(-*group, libc::SIGTERM) };
    }
}

/// The signal that asked this process to stop, 0 while none has. Set by `on_stop`, polled by `watch_stop`.
static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// Held by a slice for each `daemon` command it runs, and by `watch_stop` from before its stops until the exit.
static DAEMON_CALLS: Mutex<()> = Mutex::new(());

/// A slice's turn to run one `daemon` command. Once a stop signal is in, the slice stays here until
/// `watch_stop` exits the process, so it can neither start another daemon nor keep the lock from the watcher.
fn daemon_call() -> MutexGuard<'static, ()> {
    while STOP_SIGNAL.load(Ordering::SeqCst) != 0 {
        std::thread::park();
    }
    DAEMON_CALLS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `DAEMON_CALLS` once the slice's `daemon` command in flight returns. `None` when it outlives `limit`:
/// a command stuck in a read of its agent dir never returns.
fn hold_daemon_calls(limit: Duration, poll: Duration) -> Option<MutexGuard<'static, ()>> {
    let start = Instant::now();
    loop {
        match DAEMON_CALLS.try_lock() {
            Ok(held) => return Some(held),
            Err(TryLockError::Poisoned(held)) => return Some(held.into_inner()),
            Err(TryLockError::WouldBlock) if start.elapsed() > limit => return None,
            Err(TryLockError::WouldBlock) => std::thread::sleep(poll),
        }
    }
}

fn track_agent_dir(dir: &Path) {
    AGENT_DIRS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(dir.to_owned());
}

/// The only work a stop signal's handler does: one atomic store, which is async-signal-safe.
extern "C" fn on_stop(signal: libc::c_int) {
    STOP_SIGNAL.store(signal, Ordering::SeqCst);
}

/// Installs `on_stop` for SIGHUP, SIGINT and SIGTERM. `frank_proc::signal_sender::install` is never
/// called in this process on the bench path (`run.rs` dispatches `Command::Bench` before its signal setup),
/// so nothing here replaces a handler another part installed.
fn install_stop_handlers() -> std::io::Result<()> {
    let handler: extern "C" fn(libc::c_int) = on_stop;
    for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a zeroed `sigaction` is a valid starting value; the fields the kernel reads are set below.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handler as usize;
        action.sa_flags = libc::SA_RESTART;
        // SAFETY: `sa_mask` is the struct's own field.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        // SAFETY: `action` is initialised, and the old-action pointer may be null.
        if unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Polls `STOP_SIGNAL`. On a stop it waits for the slice's `daemon` command in flight, stops the daemon
/// in each tracked agent dir, names each one it could not stop, and exits with 128 plus the signal, the
/// same exit code a signalled `frank` run gives. A start in flight ends at `start_timeout`, its own bound
/// on the wait for ready; `bench.stopLimitSecs` on top covers the rest of that command.
fn watch_stop(binary: PathBuf, start_timeout: Duration, poll: Duration, stop_limit: Duration) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(poll);
            let signal = STOP_SIGNAL.load(Ordering::SeqCst);
            if signal != 0 {
                end_rival_groups();
                let limit = start_timeout.saturating_add(stop_limit);
                let held = hold_daemon_calls(limit, poll);
                let failed = stop_tracked_daemons(&binary, poll, stop_limit);
                // `eprintln!` panics when stderr is gone, as after a hangup, and the exit must still run.
                let mut stderr = std::io::stderr();
                if held.is_none() {
                    let _ = writeln!(
                        stderr,
                        "frank bench: a daemon command the bench ran is still running after {} s",
                        limit.as_secs()
                    );
                }
                for (dir, error) in failed {
                    let _ = writeln!(
                        stderr,
                        "frank bench: the daemon in {} may still run: {error:#}",
                        dir.display()
                    );
                }
                std::process::exit(128 + signal);
            }
        }
    });
}

/// Stops the daemon in each tracked agent dir and returns the dirs where that failed. The list's lock is
/// released before any daemon is stopped.
fn stop_tracked_daemons(
    binary: &Path,
    poll: Duration,
    stop_limit: Duration,
) -> Vec<(PathBuf, anyhow::Error)> {
    let dirs = AGENT_DIRS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let mut failed = Vec::new();
    for dir in dirs {
        let home = startup::Home { binary, dir };
        if let Err(error) = stop_within_limit(&home, poll, stop_limit) {
            failed.push((home.dir, error));
        }
    }
    failed
}

/// The same `daemon stop` the slices run at their end (`startup::Home::time`), killed at `bench.stopLimitSecs`.
fn stop_within_limit(
    home: &startup::Home,
    poll: Duration,
    stop_limit: Duration,
) -> anyhow::Result<()> {
    let mut command = home.command(&["daemon", "stop"]);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let start = Instant::now();
    let mut child = command.spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            anyhow::ensure!(status.success(), "daemon stop exited with {status}");
            return Ok(());
        }
        if start.elapsed() > stop_limit {
            // Not reaped: this process exits next, and a wait would have no deadline.
            let _ = child.kill();
            anyhow::bail!("daemon stop still running after {} s", stop_limit.as_secs());
        }
        std::thread::sleep(poll);
    }
}
