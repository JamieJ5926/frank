//! The daemon's session archive interval. `sessionSearch.archiveSecs` seconds apart, a thread of
//! its own starts a short-lived `frank-daemon --archive-pass` child and waits for it; the child runs
//! the incremental pass `frank sessions archive` makes over Frank's own root, so the
//! daemon's own sessions stay current without anyone running the command; the
//! `sessionSearch.roots` sources are the command's and the search's (an earlier issue). The thread keeps
//! the pass off the event loop, which never waits on a walk of the session roots.
//! `frank-archive::session_archive` stays the one owner of what a pass writes. The same pass then
//! prunes the metrics index past `metrics.retentionDays` and reclaims its free pages, so the index
//! stays bounded without anyone running `frank usage --prune`. Once a day the child first copies the
//! new account quota and balance readings to their history files (`copy_quota_history`),
//! with a log line of its own when it adds any or fails.
//!
//! The child's stderr is `daemon.log` itself, so a pass that runs across a reload still has its output:
//! the reload replaces the daemon image, and with it any thread that would read a pipe. The child writes
//! its own lines there, stamped: the phase times and one result line (a failure, the lost rows and the
//! first of its warnings with their counts, or the rows it added, the files it opened, the bytes it
//! parsed and the pass time). The daemon logs only what the child cannot: a failed start, a timeout or a
//! non-zero exit. A pass that archived is followed by the cold step (`cold_step`), which logs a line of its own.

mod cold_step;
mod retry;

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use frank_archive::index::{LiveDatabase, name_live};
use frank_archive::metrics::rollup;
use frank_archive::paths::RunEnv;
use frank_archive::session_archive::{self, Flags};
use frank_machine::process_log;
use frank_proc::process_groups::{Pgid, kill_group};
use frank_runtime::runtime::open_judge;
use frank_runtime::runtime::setup::Setup;
use frank_settings::backup::BackupSettings;
use frank_settings::decision::DecisionSettings;
use frank_settings::gate::GateSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::metrics::MetricsSettings;
use frank_settings::safe::{self, Floor};
use frank_settings::secrets::SecretsSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_tools_lanes::tools::task::brief_check;
use retry::prune_metrics;

/// Start the interval, or do nothing when `sessionSearch.archiveSecs` is `0`. The first pass runs as soon as the thread starts, so a daemon image that ends before one interval has passed still records its lanes; later passes are `sessionSearch.archiveSecs` apart. A rerun is incremental (byte-offset checkpoints), so a pass at each start adds only what is new, and the cold pass over session files the archive has never seen (an earlier issue) happens once, because the checkpoints it writes make every later pass cheap.
pub fn start(setup: Arc<Setup>, binary: PathBuf, agent_dir: PathBuf, log: PathBuf) {
    // The daemon keeps using the archive it started with, so every lane's file tools refuse it even
    // after `sessionSearch.archivePath` moves, and with the interval off.
    name_live(vec![LiveDatabase::Archive(setup.sessions_archive_location())]);
    let secs = setup
        .global_only
        .settings
        .get::<SessionSearchSettings>()
        .archive_secs;
    if secs == 0 {
        return;
    }
    // The child resolves a relative path against the agent directory again, so both paths go to it absolute.
    let Ok(agent_dir) = std::path::absolute(&agent_dir) else {
        eprintln!("frank-daemon: no session archive: cannot resolve the agent directory");
        return;
    };
    // The index file the daemon resolved at startup, handed to every child so its prune opens the same
    // database. A path that does not resolve is left out: the child resolves it again and reports the
    // same error on its prune line. The pins stay `PathBuf`s here: a non-UTF-8 pin cannot ride argv
    // (the daemon binary refuses non-UTF-8 arguments), so `run_pass_child` hands those to the child by
    // environment instead (see `pin_env`).
    let index_path = setup
        .index_location()
        .path()
        .ok()
        .and_then(|path| std::path::absolute(path).ok());
    // The sessions root the daemon resolved at startup, handed to every child so a live edit to `sessionDir`
    // cannot move one pass to another root. A root that does not resolve is left out, and the child resolves it.
    let session_root = setup
        .sessions_root(None)
        .ok()
        .and_then(|path| std::path::absolute(path).ok());
    // The archive file the daemon resolved at startup, handed to every child so a live edit to
    // `sessionSearch.archivePath` cannot send one pass to a new file while the settle facts write the startup one.
    // A path that does not resolve is left out, so the child resolves it from its own settings.
    let archive_path = session_archive::archive_path(
        &agent_dir,
        setup.loaded.settings.get::<SessionSearchSettings>().archive_path.as_deref(),
    )
    .ok()
    .and_then(|path| std::path::absolute(path).ok());
    // The metrics prune values the daemon resolved at its start, handed to every child so a live edit
    // to `metrics.enabled`, `retentionDays` or `maxDbBytes` cannot make a child prune before a restart.
    let prune = PrunePin::of(&setup.loaded.settings.get::<MetricsSettings>());
    let thread = std::thread::Builder::new()
        .name("frank-session-archive".to_owned())
        .spawn(move || {
            loop {
                let started = Instant::now();
                let failure = run_pass_child(
                    &binary,
                    &setup.cwd,
                    &agent_dir,
                    &log,
                    index_path.as_deref(),
                    archive_path.as_deref(),
                    session_root.as_deref(),
                    secs,
                    prune,
                );
                if let Some(failure) = failure {
                    eprintln!("frank-daemon: session archive: {failure}");
                }
                // Sleep only the rest of the interval: a pass that took time does not push the
                // next start a full interval past it.
                std::thread::sleep(
                    Duration::from_secs(secs).saturating_sub(started.elapsed()),
                );
            }
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to run the session archive: {error}");
    }
}

/// The argument that makes the daemon binary run one pass and exit.
pub const PASS_FLAG: &str = "--archive-pass";

/// Environment overrides for a pin whose path is not UTF-8: UTF-8-only argv cannot carry such a
/// path (the daemon binary refuses a non-UTF-8 argument), so it travels by environment instead,
/// where an `OsString` value keeps its raw bytes on Unix. One name per pin, named for its flag.
const INDEX_PATH_ENV: &str = "FRANK_ARCHIVE_INDEX_PATH";
const ARCHIVE_PATH_ENV: &str = "FRANK_ARCHIVE_ARCHIVE_PATH";
const SESSION_ROOT_ENV: &str = "FRANK_ARCHIVE_SESSION_ROOT";

/// The arguments `run_pass_child` passes: `--cwd <path>`, `--agent-dir <path>` (the daemon's own),
/// `--index-path <path>` (the index file the daemon resolved), `--archive-path <path>` (the archive file it
/// resolved), `--session-root <path>` (the sessions root it resolved), then `--safe` when the daemon runs on
/// the safe floor, and `--last-good` too when that floor is the last-good one, then
/// `--deadline-secs <n>`, the seconds after which the child ends itself, and `--daemon-pid <pid>`,
/// the daemon whose end also ends the child, then the metrics prune pin:
/// `--prune-retention-days <n>`, `--prune-max-db-bytes <n>` and `--prune-busy-timeout-ms <n>`, plus
/// `--prune-off` when metrics were off.
struct ChildArgs {
    cwd: PathBuf,
    agent_dir: Option<PathBuf>,
    index_path: Option<PathBuf>,
    archive_path: Option<PathBuf>,
    session_root: Option<PathBuf>,
    safe: bool,
    last_good: bool,
    deadline_secs: Option<u64>,
    daemon_pid: Option<u64>,
    prune: Option<PrunePin>,
}

/// The metrics prune settings the daemon resolved at its start. The child prunes with these instead of
/// its own fresh load, so a live edit to the metrics keys cannot delete rows or shorten the prune's
/// busy wait before the daemon restarts.
#[derive(Clone, Copy)]
struct PrunePin {
    enabled: bool,
    retention_days: u64,
    max_db_bytes: u64,
    busy_timeout_ms: u64,
}

impl PrunePin {
    fn of(metrics: &MetricsSettings) -> Self {
        Self {
            enabled: metrics.enabled,
            retention_days: metrics.retention_days,
            max_db_bytes: metrics.max_db_bytes,
            busy_timeout_ms: metrics.busy_timeout_ms,
        }
    }
}

const CHILD_USAGE: &str =
    "the archive pass takes --cwd <path> [--agent-dir <path>] [--index-path <path>] [--archive-path <path>] [--session-root <path>] [--safe [--last-good]] [--deadline-secs <n>] [--daemon-pid <pid>] [--prune-retention-days <n> --prune-max-db-bytes <n> [--prune-busy-timeout-ms <n>] [--prune-off]]";

/// The path after `--cwd` or `--agent-dir`. A missing value, or one that is itself a flag, is a usage error.
fn path_value(rest: &mut std::slice::Iter<'_, String>, args: &[String]) -> Result<PathBuf, String> {
    match rest.next() {
        Some(value) if !value.starts_with("--") => Ok(PathBuf::from(value)),
        _ => Err(format!("{CHILD_USAGE}, got {args:?}")),
    }
}

/// The whole number after a numeric flag such as `--deadline-secs`. A missing or non-numeric value is a usage error.
fn number_value(rest: &mut std::slice::Iter<'_, String>, args: &[String]) -> Result<u64, String> {
    match rest.next().map(|value| value.parse::<u64>()) {
        Some(Ok(secs)) => Ok(secs),
        _ => Err(format!("{CHILD_USAGE}, got {args:?}")),
    }
}

fn parse_child_args(args: &[String]) -> Result<ChildArgs, String> {
    let mut cwd = None;
    let mut agent_dir = None;
    let mut index_path = None;
    let mut archive_path = None;
    let mut session_root = None;
    let mut safe = false;
    let mut last_good = false;
    let mut deadline_secs = None;
    let mut daemon_pid = None;
    let mut prune_retention_days = None;
    let mut prune_max_db_bytes = None;
    let mut prune_busy_timeout_ms = None;
    let mut prune_off = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--cwd" => cwd = Some(path_value(&mut rest, args)?),
            "--agent-dir" => agent_dir = Some(path_value(&mut rest, args)?),
            "--index-path" => index_path = Some(path_value(&mut rest, args)?),
            "--archive-path" => archive_path = Some(path_value(&mut rest, args)?),
            "--session-root" => session_root = Some(path_value(&mut rest, args)?),
            "--safe" => safe = true,
            "--last-good" => last_good = true,
            "--deadline-secs" => deadline_secs = Some(number_value(&mut rest, args)?),
            "--daemon-pid" => daemon_pid = Some(number_value(&mut rest, args)?),
            "--prune-retention-days" => prune_retention_days = Some(number_value(&mut rest, args)?),
            "--prune-max-db-bytes" => prune_max_db_bytes = Some(number_value(&mut rest, args)?),
            "--prune-busy-timeout-ms" => {
                prune_busy_timeout_ms = Some(number_value(&mut rest, args)?)
            }
            "--prune-off" => prune_off = true,
            _ => return Err(format!("{CHILD_USAGE}, got {args:?}")),
        }
    }
    let Some(cwd) = cwd else {
        return Err(format!("{CHILD_USAGE}, got {args:?}"));
    };
    if last_good && !safe {
        return Err("--last-good needs --safe".to_owned());
    }
    let prune = match (prune_retention_days, prune_max_db_bytes, prune_busy_timeout_ms) {
        (Some(retention_days), Some(max_db_bytes), busy_timeout_ms) => Some(PrunePin {
            enabled: !prune_off,
            retention_days,
            max_db_bytes,
            busy_timeout_ms: busy_timeout_ms.unwrap_or(30_000),
        }),
        (None, None, None) if !prune_off => None,
        _ => return Err(format!("{CHILD_USAGE}, got {args:?}")),
    };
    // A non-UTF-8 pin travelled by environment (see `pin_env`): it wins over the argv flag for
    // that field, and an empty value pins nothing, so a flagless manual invocation with a stray
    // empty variable still resolves its own path.
    let env_pin = |name: &str| match std::env::var_os(name) {
        Some(value) if !value.is_empty() => Some(PathBuf::from(value)),
        _ => None,
    };
    if let Some(pin) = env_pin(INDEX_PATH_ENV) {
        index_path = Some(pin);
    }
    if let Some(pin) = env_pin(ARCHIVE_PATH_ENV) {
        archive_path = Some(pin);
    }
    if let Some(pin) = env_pin(SESSION_ROOT_ENV) {
        session_root = Some(pin);
    }
    Ok(ChildArgs {
        cwd,
        agent_dir,
        index_path,
        archive_path,
        session_root,
        safe,
        last_good,
        deadline_secs,
        daemon_pid,
        prune,
    })
}

/// The floor the daemon engaged. The daemon passes its agent directory as `--agent-dir`, so the floor
/// reads the same record the daemon chose; without it (a manual invocation) the directory comes from
/// the environment the way the child's own settings load resolves it. A last-good record that is gone
/// or unreadable since the daemon engaged it falls back to the slim floor for this pass, with a note.
fn child_floor(last_good: bool, agent_dir: Option<PathBuf>) -> anyhow::Result<Floor> {
    let agent_dir = match agent_dir {
        Some(agent_dir) => agent_dir,
        None => {
            let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
            frank_config::app::process_agent_dir(&app)?
        }
    };
    match Floor::choose(last_good, &agent_dir) {
        Err(error) if last_good => {
            log_line(&format!(
                "frank-daemon: session archive: last-good floor unreadable, the pass runs on the slim floor: {error:#}"
            ));
            Ok(Floor::Slim)
        }
        result => result,
    }
}

/// Write one stamped line to the pass child's stderr, which `run_pass_child` points at `daemon.log`. One
/// write per line, so it cannot interleave with the daemon's own lines; a line break inside the text
/// becomes ` | `. A failed write is ignored: `eprintln!` would panic and end the pass before its prune.
fn log_line(line: &str) {
    let _ = std::io::stderr().write_all(process_log::stamp(&line.replace('\n', " | ")).as_bytes());
}

/// The result line of one pass, as the child logs it.
fn log_result(result: &str) {
    log_line(&format!("frank-daemon: session archive: {result}"));
}

/// The child side of `run_pass_child`: engage the safe floor when asked, load the settings for
/// `--cwd <path>`, run one pass, log its line and exit. The pass runs in this process so
/// its heap returns to the OS at exit. With `--deadline-secs` a watchdog thread ends the process at
/// that deadline even if the pass hangs, so the archive lock is released whatever the parent did. With `--daemon-pid` a second thread ends the process once that pid is no
/// longer its parent, that is once the daemon stopped or was killed; a reload execs in place and keeps
/// the pid. Ending mid-pass is safe for the same reason the deadline is: SQLite rolls the open
/// transaction back, the kernel drops the archive lock and the next pass resumes from its checkpoints.
pub fn run_child(args: &[String]) -> ExitCode {
    let parsed = match parse_child_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            log_result(&format!("failed: {message}"));
            return ExitCode::from(2);
        }
    };
    // Before any settings or path read, as in `run_from_args`: the environment may name another folder.
    if let Some(agent_dir) = &parsed.agent_dir {
        if let Err(err) = frank_config::app::set_daemon_agent_dir(agent_dir.clone()) {
            log_result(&format!("failed: {err}"));
            return ExitCode::from(2);
        }
    }
    if let Some(secs) = parsed.deadline_secs {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            log_line(&format!(
                "frank-daemon: session archive: pass timed out after {secs}s and was killed"
            ));
            std::process::exit(124);
        });
    }
    if let Some(daemon) = parsed.daemon_pid {
        std::thread::spawn(move || {
            // Also true at the first look when the daemon died before this thread started.
            while u64::from(std::os::unix::process::parent_id()) == daemon {
                std::thread::sleep(Duration::from_millis(POLL_MS));
            }
            log_line(&format!(
                "frank-daemon: session archive: the daemon (pid {daemon}) is gone, pass ended"
            ));
            std::process::exit(1);
        });
    }
    // Before the settings load, as in `serve`: a safe child reads no user settings file.
    if parsed.safe {
        match child_floor(parsed.last_good, parsed.agent_dir) {
            Ok(floor) => safe::engage(floor),
            Err(error) => {
                log_result(&format!("failed: safe floor: {error:#}"));
                return ExitCode::FAILURE;
            }
        }
    }
    let setup = match Setup::load_quiet_in(parsed.cwd, None) {
        Ok(setup) => setup,
        Err(error) => {
            log_result(&format!("failed: load settings: {error:#}"));
            return ExitCode::FAILURE;
        }
    };
    // Before the pass, so a pass that fails or runs into its deadline does not hold the copy back.
    match copy_quota_history(&setup, parsed.index_path.as_deref(), parsed.prune) {
        Ok(0) => {}
        Ok(added) => log_line(&format!(
            "frank-daemon: session archive: quota history: copied {added} new account reading(s)"
        )),
        Err(error) => log_line(&format!("frank-daemon: session archive: quota history: failed: {error:#}")),
    }
    let (line, archived) = pass(
        &setup,
        parsed.index_path.as_deref(),
        parsed.archive_path.as_deref(),
        parsed.session_root.as_deref(),
        parsed.prune,
    );
    log_result(&line);
    // After the pass has logged its line and freed its lock, so the step cannot change its result.
    if let Some(archive) = archived {
        let settings = &setup.loaded.settings;
        if let Some(line) = cold_step::run(
            &setup.agent_dir,
            &archive,
            settings.get::<SessionSearchSettings>(),
            settings.get::<BackupSettings>().sessions_secs,
            i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX),
        ) {
            log_result(&line);
        }
    }
    ExitCode::SUCCESS
}

/// Copies the account quota and balance readings their history files do not hold yet, once a day, and
/// returns how many it added. Does nothing with metrics off or without an index. A copy that failed
/// runs again at the next pass. `index_path` and `prune` are the daemon's pins, as in `pass`.
fn copy_quota_history(
    setup: &Setup,
    index_path: Option<&Path>,
    prune: Option<PrunePin>,
) -> anyhow::Result<u64> {
    let prune =
        prune.unwrap_or_else(|| PrunePin::of(&setup.loaded.settings.get::<MetricsSettings>()));
    let mut location = setup.index_location();
    if let Some(index_path) = index_path {
        location.metrics_db = Some(index_path.to_path_buf());
    }
    location.busy_timeout_ms = prune.busy_timeout_ms;
    let db = location.path()?;
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    if !prune.enabled || !db.try_exists()? || !rollup::daily_copy_due(&db, now_ms) {
        return Ok(0);
    }
    rollup::copy_daily(&location.open()?.conn, &db, now_ms)
}

/// The longest one pass may run before the daemon kills it: ten archive intervals, and at least a
/// minute. A cold pass over a large session tree takes seconds (`docs/daemon.md`), so this only ends
/// a child that has hung and would hold the archive lock until the daemon restarts.
fn pass_deadline(secs: u64) -> Duration {
    Duration::from_secs(secs.saturating_mul(10).max(60))
}

/// How often the daemon looks again at the pass child, and the child at its parent.
const POLL_MS: u64 = 50;

/// Run one pass in a child `binary --archive-pass --cwd <cwd> --agent-dir <agent_dir> --deadline-secs <n>`
/// and return what the daemon has to log about it: `None` for a child that exited zero, having logged its own
/// result line. The child inherits the daemon's environment; it takes the daemon's
/// agent directory, index file (`--index-path`, when the daemon resolved one), archive file
/// (`--archive-path`, when resolved), sessions root (`--session-root`, when resolved) and safe floor,
/// and its stderr is `log` (`daemon.log`), opened to append. A pass still running when `log` rotates
/// keeps its descriptor, so its later lines land in the rotated copy (`daemon.log.1`). The
/// child ends itself at the same deadline, or once this daemon process is gone (see `run_child`). The child runs in its own process group,
/// so a pass that outlives its deadline is killed with its group, and a group the child left behind
/// is killed once the child exits.
#[allow(clippy::too_many_arguments)]
fn run_pass_child(
    binary: &Path,
    cwd: &Path,
    agent_dir: &Path,
    log: &Path,
    index_path: Option<&Path>,
    archive_path: Option<&Path>,
    session_root: Option<&Path>,
    secs: u64,
    prune: PrunePin,
) -> Option<String> {
    let limit = pass_deadline(secs);
    // Residuals, accepted: the child still loads its settings afresh, so a malformed user settings file fails
    // that load and the pass reports `failed: load settings` with no pin to fall back on. The pins cover the
    // destructive identity (root, index, archive file, metrics switch and prune values), not every setting. A
    // daemon that outlives its binary's replacement gets the old binary's usage error (exit 2) each interval,
    // reported as a failed pass like any other rejected flag, until it reloads.
    let log = match OpenOptions::new().create(true).append(true).open(log) {
        Ok(file) => file,
        Err(error) => {
            return Some(format!(
                "failed: start the archive pass: open daemon.log: {error}"
            ));
        }
    };
    let mut command = Command::new(binary);
    command
        .arg(PASS_FLAG)
        .arg("--cwd")
        .arg(cwd)
        .arg("--agent-dir")
        .arg(agent_dir)
        .arg("--deadline-secs")
        .arg(limit.as_secs().to_string())
        .arg("--daemon-pid")
        .arg(std::process::id().to_string());
    command
        .arg("--prune-retention-days")
        .arg(prune.retention_days.to_string())
        .arg("--prune-max-db-bytes")
        .arg(prune.max_db_bytes.to_string())
        .arg("--prune-busy-timeout-ms")
        .arg(prune.busy_timeout_ms.to_string());
    if !prune.enabled {
        command.arg("--prune-off");
    }
    // A UTF-8 pin rides its argv flag as before; a non-UTF-8 one cannot (the child binary refuses
    // a non-UTF-8 argument), so it travels by environment (`pin_env`): lossy text would corrupt it.
    pin_env(&mut command, "--index-path", INDEX_PATH_ENV, index_path);
    pin_env(&mut command, "--archive-path", ARCHIVE_PATH_ENV, archive_path);
    pin_env(
        &mut command,
        "--session-root",
        SESSION_ROOT_ENV,
        session_root,
    );
    if safe::active() {
        command.arg("--safe");
    }
    if safe::last_good() {
        command.arg("--last-good");
    }
    let mut child = match command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => return Some(format!("failed: start the archive pass: {error}")),
    };
    let group = Pgid::new(child.id());
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(POLL_MS)),
            Ok(None) => {
                if let Some(group) = Pgid::new(child.id()) {
                    kill_group(group);
                }
                let _ = child.wait();
                return Some(format!(
                    "failed: archive pass timed out after {}s and was killed",
                    limit.as_secs()
                ));
            }
            Err(error) => return Some(format!("failed: wait for the archive pass: {error}")),
        }
    };
    // A grandchild the child left in its group is killed here. A group already gone is the normal case
    // and is ignored.
    if let Some(group) = group {
        kill_group(group);
    }
    (!status.success()).then(|| format!("failed: archive pass exited {status}"))
}

/// Hand one resolved pin to the child: by its argv flag when the path is UTF-8, else by the
/// `env` variable where an `OsString` value keeps the raw bytes on Unix. The child reads the
/// environment pin before the flag (`parse_child_args`), so the two never disagree.
fn pin_env(command: &mut Command, flag: &'static str, env: &'static str, pin: Option<&Path>) {
    let Some(pin) = pin else {
        return;
    };
    match pin.to_str() {
        Some(text) => {
            command.arg(flag).arg(text);
        }
        None => {
            command.env(env, pin.as_os_str());
        }
    }
}

/// The search tables' move (`session_archive::hit_move`): the metrics index the pass resolved, and the archive
/// file the pass wrote. Returns the log piece, or `None` when there was nothing to do.
fn move_hits(
    setup: &Setup,
    index_path: Option<&Path>,
    archive: &Path,
    now_ms: i64,
) -> anyhow::Result<Option<String>> {
    let mut location = setup.index_location();
    if let Some(index_path) = index_path {
        // An absolute path resolves to itself, so `open` reaches the same file as the pass.
        location.metrics_db = Some(index_path.to_path_buf());
    }
    location.busy_timeout_ms = location
        .busy_timeout_ms
        .max(frank_archive::index::WRITER_BUSY_TIMEOUT_MS);
    let frank_archive::index::Store { conn: metrics, .. } = location.open()?;
    let archive_settings = setup.loaded.settings.get::<SessionSearchSettings>();
    let archive_db = session_archive::open_derived(archive, archive_settings.archive_busy_timeout_ms)?;
    let floor_gb = setup.loaded.settings.get::<GateSettings>().disk_floor_gb;
    let has_room = || !frank_loadbalance::disk::disk_floor(archive, floor_gb).is_short();
    let roles = session_archive::archive_roles(&setup.loaded.settings);
    session_archive::hit_move::run(&metrics, &archive_db, now_ms, &roles, &has_room)
}

/// One pass: the session archive over Frank's own root, then the metrics prune and reclaim when
/// `metrics.enabled` is on. A pass that runs again on the same UTC day finds the cutoff already
/// pruned and deletes nothing. `index_path` pins the index for both the archive's ingestion and the
/// prune, so a live `metrics.dbPath` edit cannot split them across two databases. `prune` pins the
/// metrics prune values the daemon resolved; `None` reads this process's own settings. Returns the
/// line, and the archive file when the pass wrote it: `None` after a failure, a skip or a lost row.
fn pass(
    setup: &Setup,
    index_path: Option<&Path>,
    archive_path: Option<&Path>,
    session_root: Option<&Path>,
    prune: Option<PrunePin>,
) -> (String, Option<PathBuf>) {
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    // The daemon waits for another archive run's lock: the run caps this at sessionSearch.archiveSecs.
    let flags = Flags {
        own_root_only: true,
        lock_wait_secs: Some(u64::MAX),
        ..Flags::default()
    };
    let started = Instant::now();
    let judge = setup.loaded.settings.get::<JudgeSettings>();
    let decision = setup.loaded.settings.get::<DecisionSettings>();
    let secrets = setup.loaded.settings.get::<SecretsSettings>();
    let env = RunEnv {
        agent_dir: &setup.agent_dir,
        cwd: &setup.cwd,
        session_dir_env: &setup.app.session_dir_env,
        sessions_dir_name: &setup.app.sessions_dir_name,
        settings: &setup.loaded.settings,
        global: &setup.global_only.settings,
        index_path,
        archive_path,
        session_root,
        metrics_enabled: prune.map(|pin| pin.enabled),
        playbook_of: brief_check::playbook_of,
        open_judge: &|| {
            open_judge(
                decision,
                secrets,
                setup.loaded.settings.get::<SessionSearchSettings>(),
                &setup.agent_dir,
                &setup.cwd,
                setup.loaded.settings.http_stream_event_max_bytes,
                Duration::from_secs(judge.timeout_secs),
            )
        },
    };
    let result = session_archive::run(&env, &flags, now_ms);
    let elapsed_ms = started.elapsed().as_millis();
    let mut archived = None;
    let line = match result {
        Err(error) => format!("failed: {error:#}"),
        Ok(out) => {
            let archive_file = out.path.clone();
            let p = out.phases;
            let other = elapsed_ms.saturating_sub((p.walk + p.metrics_catchup + p.program_tables
                + p.tsv_imports + p.lock_wait + p.index_open + p.archive_open + p.lane_rows + p.usage + p.docs
                + p.lane_outcomes + p.ask_records + p.tool_prune + p.fts_merge + p.vacuum + p.totals
                + p.wal_truncate) as u128);
            log_line(&format!("frank-daemon: session archive phases: walk={} metrics_catchup={} program_tables={} tsv_imports={} other={other} lock_held={} lock_wait={} \
                       index_open={} archive_open={} lane_rows={} usage={} docs={} lane_outcomes={} ask_records={} tool_prune={} fts_merge={} vacuum={} totals={} wal_truncate={}",
                p.walk, p.metrics_catchup, p.program_tables, p.tsv_imports, p.lock_held, p.lock_wait,
                p.index_open, p.archive_open, p.lane_rows, p.usage, p.docs, p.lane_outcomes, p.ask_records,
                p.tool_prune, p.fts_merge, p.vacuum, p.totals, p.wal_truncate));
            let report = out.report;
            let added = format!("+{} messages, +{} usage rows, {} documents updated ({} messages total); files_opened={} bytes_parsed={} in {} ms",
                report.messages_added, report.usage_added, report.docs_updated, out.totals.messages,
                report.parsed.files, report.parsed.bytes, elapsed_ms);
            let added = match out.notes.iter().find(|note| note.starts_with("archive skipped")) {
                Some(note) => format!("{added}; {note}"),
                None => {
                    archived = report.lost.is_empty().then_some(out.path);
                    added
                }
            };
            let line = match report.lost.first() {
                Some(first) => format!(
                    "{added}; {} lost row(s), first: {} lost to {}",
                    report.lost.len(),
                    first.write,
                    first.cause.label()
                ),
                None => added,
            };
            let line = match report.warnings.first() {
                Some(first) => format!(
                    "{line}; {} warnings, first: {first}",
                    report.warnings.len()
                ),
                None => line,
            };
            // Outside the metrics switch: the search tables move whether or not metrics are on, and before the
            // prune, which runs with its byte cap off while they remain.
            let line = match move_hits(setup, index_path, &archive_file, now_ms) {
                Ok(Some(piece)) => format!("{line}; {piece}"),
                Ok(None) => line,
                Err(error) => format!("{line}; hit move: failed: {error:#}"),
            };
            match prune_metrics(setup, now_ms, index_path, prune) {
                Ok(Some(piece)) => format!("{line}; {piece}"),
                Ok(None) => line,
                Err(error) => format!("{line}; metrics prune: failed: {error:#}"),
            }
        }
    };
    (line, archived)
}
