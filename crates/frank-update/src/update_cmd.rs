//! `frank update`: fetch, build and install the branch the global `[update]` settings name.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use frank_rpc::daemon::{DaemonPaths, LANE_DAEMON_SOCKET_ENV};
use frank_rpc::protocol::DaemonStatus;
use frank_settings::Settings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::update::UpdateSettings;

use crate::update::{self, Update};

#[path = "install_gate.rs"]
pub(crate) mod install_gate;

use install_gate::{append_installed_row, install_gate_ledger, newest_verdict_row, refuse_install};

/// Fetches, and then either reports or installs. Returns the exit code: 0 when the install is on
/// the fetched commit, 1 on a failure or a `--check` that found the branch ahead, 2 when
/// `update.repo` is unset.
pub fn run(
    check: bool,
    sha: Option<&str>,
    settings: &Settings,
    agent_dir: &Path,
    probe: fn(&Path) -> Option<DaemonStatus>,
) -> Result<u8> {
    if !check && refused_in_lane() {
        return Ok(1);
    }
    // The agent directory as an absolute path, taken while the working directory still exists: the
    // update worktree and the recorder are built from it and run from other directories.
    let agent_dir = std::path::absolute(agent_dir)?;
    let target = match update::resolve(settings, &agent_dir) {
        Ok(target) => target,
        Err(error) => return Ok(refuse(&error)),
    };
    // A run that builds or installs holds the update lock to its end, so two runs never share the worktree, the target or the install dir.
    let _lock = if check {
        None
    } else {
        Some(take_lock(&agent_dir)?)
    };
    let fetched = match update::fetch(&target) {
        Ok(fetched) => fetched,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return Ok(1);
        }
    };
    let old = match &fetched.installed {
        Some(installed) => format!("frank {} ({})", version_of(&installed.line), installed.sha),
        None => "frank (not installed)".to_string(),
    };
    if check {
        return Ok(report(&target, &fetched, &old));
    }
    // `--sha` builds the named commit whatever is installed, so it skips the up-to-date and build-input shortcuts.
    let pinned = match sha {
        Some(sha) => match update::pinned(&target, sha, &fetched.sha) {
            Ok(full) => Some(full),
            Err(error) => {
                eprintln!("frank: {error:#}");
                return Ok(1);
            }
        },
        None => None,
    };
    let built = pinned.as_deref().unwrap_or(&fetched.sha);
    if pinned.is_none() && !fetched.stale() {
        println!("{old} is up to date");
        return Ok(0);
    }
    if let Some(installed) = fetched.installed.as_ref().filter(|_| pinned.is_none()) {
        match update::build_inputs_changed(&target, &installed.sha, &fetched.sha) {
            Ok(false) => {
                println!(
                    "no build input changed between {} and {}: the installed build stays, so no build, install or reload runs",
                    installed.sha, fetched.sha
                );
                return Ok(0);
            }
            Ok(true) => {}
            Err(error) => eprintln!("frank: {error:#}; building"),
        }
    }
    // The install gate runs before the build, once `built` is known from the fetch (or the pinned sha).
    // A build without a PASS install-verify verdict is handed to tools/install-verify.sh, which probes it,
    // installs it through its own `frank update` and appends the verdict row; a pinned --sha is not the
    // branch head that verifier probes, so it is refused instead.
    let install_ledger = install_gate_ledger(&target);
    if let Some(ledger) = &install_ledger {
        let row = newest_verdict_row(ledger, built)?;
        if row.as_deref().and_then(|line| line.split_whitespace().nth(3)) != Some("PASS") {
            let installed = fetched.installed.as_ref().map(|installed| installed.sha.as_str());
            if pinned.is_some() {
                return Ok(refuse_install(ledger, installed, built, row.as_deref()));
            }
            println!(
                "no PASS install-verify verdict for {built} in {}; running the install-verify script",
                ledger.display()
            );
            // The verifier runs `frank update` itself, which takes the update lock; holding it here would deadlock.
            drop(_lock);
            return Ok(run_install_verify(&target, &agent_dir, built));
        }
    }
    println!(
        "building {} in {} into {}",
        built,
        target.worktree.display(),
        target.target.display()
    );
    let previous = fetched
        .installed
        .as_ref()
        .map_or("none", |installed| installed.sha.as_str());
    if let Err(error) = update::build(&target, built, previous) {
        eprintln!("frank: {error:#}");
        return Ok(1);
    }
    match update::install(&target, built) {
        Ok(new) => {
            println!(
                "installed frank {} ({}) in {}; was {}",
                version_of(&new.line),
                new.sha,
                target.bin_dir.display(),
                old
            );
            if let Some(ledger) = &install_ledger {
                append_installed_row(ledger, fetched.installed.as_ref().map(|installed| installed.sha.as_str()), &new.sha);
            }
            if settings.get::<UpdateSettings>().record_build_metrics {
                let prev = fetched
                    .installed
                    .as_ref()
                    .map_or("", |installed| installed.sha.as_str());
                spawn_build_recorder(&target, &agent_dir, &new.sha, prev);
            }
            if let Some(installed) = &fetched.installed {
                println!(
                    "{}",
                    update::change_note(
                        &target.note_source(),
                        &installed.sha,
                        &new.sha,
                        version_of(&installed.line),
                        version_of(&new.line),
                    )
                );
            }
            let paths = DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, &agent_dir);
            let refused = paths
                .as_ref()
                .is_ok_and(|paths| print_live_build(paths, &new.sha, probe));
            if !refused {
                println!(
                    "a running frank-daemon reloads onto the new build once its daemon.reloadMinIntervalSecs has passed, no restart needed"
                );
            }
            let names = settings.get::<UpdateSettings>().probes.clone();
            let results = update::probes_after_install(&target, built);
            if target.probe_script.is_empty() && !names.is_empty() {
                println!("no probes configured: update.probeScript is empty");
            }
            let probe_out = agent_dir.join("data").join("probes-after-install.out");
            match update::start_probe_script(&target, &names, &probe_out) {
                Ok(Some(pid)) => {
                    // The next run's take_lock waits for this pid, so it never builds over a probe still running.
                    if let Err(error) = fs::write(probe_pid_path(&agent_dir), probe_record(pid)) {
                        eprintln!("frank: probe pid: {error:#}");
                    }
                    println!(
                        "probes {} run detached; their PASS, FAIL and SKIP lines land in {}",
                        names.join(" "),
                        probe_out.display()
                    );
                }
                Ok(None) => {}
                Err(error) => eprintln!("frank: probes: {error:#}"),
            }
            for result in &results {
                println!("{}", result.line);
            }
            let logged = paths.map_err(anyhow::Error::from).and_then(|paths| {
                update::append_probe_log(&update::probes_log_path(paths.dir()), &new.sha, &results)
            });
            if let Err(error) = logged {
                eprintln!("frank: probe log: {error:#}");
            }
            if results.iter().any(|result| !result.pass) {
                // The replaced build is kept under builds/, so a rollback needs one.
                match update::kept_builds(&target.bin_dir) {
                    Ok(kept) if !kept.is_empty() => {
                        println!("roll back with: frank update --rollback");
                    }
                    Ok(_) => {
                        let why = if target.keep_builds == 0 {
                            "update.keepBuilds is 0"
                        } else if fetched.installed.is_none() {
                            "first install"
                        } else {
                            "the replaced build was not kept, see the warning above"
                        };
                        println!(
                            "no rollback: {} has no kept build ({why})",
                            target.bin_dir.display()
                        );
                    }
                    Err(error) => println!(
                        "no rollback: cannot read {}/builds: {error:#}",
                        target.bin_dir.display()
                    ),
                }
                return Ok(1);
            }
            Ok(0)
        }
        Err(error) => {
            eprintln!("frank: {error:#}");
            Ok(1)
        }
    }
}

/// `frank update --covers BUILT HEAD`: exit 0 when no build input changed between the commits BUILT and HEAD, 1 when a build is
/// needed (a dirty BUILT and a git error count too), 2 when update.repo is refused. Fetches, builds and installs nothing and prints
/// nothing on success, so the landing script can ask it (tools/land-branch.sh, installed_holds).
pub fn covers(built: &str, head: &str, settings: &Settings, agent_dir: &Path) -> Result<u8> {
    let agent_dir = std::path::absolute(agent_dir)?;
    let target = match update::resolve(settings, &agent_dir) {
        Ok(target) => target,
        Err(error) => return Ok(refuse(&error)),
    };
    Ok(match update::build_inputs_changed(&target, built, head) {
        Ok(false) => 0,
        Ok(true) => 1,
        Err(error) => {
            eprintln!("frank: {error:#}");
            1
        }
    })
}

/// Prints the kept builds, newest first. Exits 0.
pub fn list(settings: &Settings, agent_dir: &Path) -> Result<u8> {
    let dirs = update::install_dirs(settings, agent_dir)?;
    let builds = update::kept_builds(&dirs.bin_dir)?;
    print_kept(&dirs.bin_dir, &builds);
    Ok(0)
}

/// Installs the newest kept build, or the kept build with `sha`, and keeps the build it replaces.
/// Exits 0 when installed, 1 on an unknown sha, no kept build, or an install error.
pub fn rollback(
    sha: Option<&str>,
    settings: &Settings,
    agent_dir: &Path,
    probe: fn(&Path) -> Option<DaemonStatus>,
) -> Result<u8> {
    if refused_in_lane() {
        return Ok(1);
    }
    let agent_dir = std::path::absolute(agent_dir)?;
    let dirs = update::install_dirs(settings, &agent_dir)?;
    // The rollback writes the bin dir, so it takes the same lock as an install.
    let _lock = take_lock(&agent_dir)?;
    let builds = update::kept_builds(&dirs.bin_dir)?;
    let chosen = match sha {
        None => builds.first(),
        Some(sha) => builds.iter().find(|build| build.sha == sha),
    };
    let Some(build) = chosen else {
        match sha {
            Some(sha) => eprintln!(
                "frank: no kept build with sha {sha} in {}",
                dirs.bin_dir.display()
            ),
            None => eprintln!("frank: no kept build in {}", dirs.bin_dir.display()),
        }
        return Ok(1);
    };
    let old = update::installed(&dirs.bin_dir)
        .map(|installed| format!("frank {} ({})", version_of(&installed.line), installed.sha))
        .unwrap_or_else(|_| "frank (not installed)".to_string());
    let new = match update::rollback(&dirs, build) {
        Ok(new) => new,
        Err(error) => {
            eprintln!("frank: {error:#}");
            return Ok(1);
        }
    };
    println!(
        "installed frank {} ({}) in {}; was {}",
        version_of(&new.line),
        new.sha,
        dirs.bin_dir.display(),
        old
    );
    let paths = DaemonPaths::resolve(&settings.get::<DaemonSettings>().dir, &agent_dir);
    if let Ok(paths) = &paths {
        print_live_build(paths, &new.sha, probe);
    }
    Ok(0)
}

/// Runs the update worktree's `tools/install-verify.sh` for `built`: it probes the candidate pair, installs
/// through its own `frank update` and appends the verdict row. The worktree is put on `built` first, because
/// the verifier refuses to run from a tree behind origin/main. The caller has released the update lock, so
/// the verifier's own `frank update` can take it.
fn run_install_verify(target: &Update, agent_dir: &Path, built: &str) -> u8 {
    if let Err(error) = update::prepare_worktree(target, built) {
        eprintln!("frank: {error:#}");
        return 1;
    }
    let script = target.worktree.join("tools/install-verify.sh");
    if !script.is_file() {
        eprintln!(
            "frank: {} is missing; cannot run install-verify; nothing installed",
            script.display()
        );
        return 1;
    }
    // --install-anyway: a person ran `frank update`, so an `update.install = manual` host installs too.
    match Command::new("bash")
        .arg(&script)
        .arg("--install-anyway")
        .current_dir(&target.worktree)
        .env("FRANK_CODING_AGENT_DIR", agent_dir)
        .status()
    {
        Ok(status) => u8::try_from(status.code().unwrap_or(1)).unwrap_or(1),
        Err(error) => {
            eprintln!("frank: cannot run {}: {error:#}", script.display());
            1
        }
    }
}

/// One line per kept build, newest first. Prints a line naming `bin_dir` when there are none.
fn print_kept(bin_dir: &Path, builds: &[update::KeptBuild]) {
    if builds.is_empty() {
        println!("no kept builds in {}", bin_dir.display());
        return;
    }
    for build in builds {
        println!(
            "{} {} {}",
            build.version,
            build.sha,
            build.replaced.format("%Y-%m-%dT%H:%M:%S")
        );
    }
}

/// Holds `<agent dir>/update/update.lock` for one update run. A run that finds it held says so and waits for
/// the holder to finish. The flock is released when the holder exits, even when it crashes.
fn take_lock(agent_dir: &Path) -> Result<File> {
    let path = agent_dir.join("update").join("update.lock");
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            println!("frank update: another frank update is running; waiting for it to finish");
            file.lock()
                .with_context(|| format!("lock {}", path.display()))?;
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    }
    wait_for_previous_probe(agent_dir);
    Ok(file)
}

/// The pid file a run writes for the detached probe it started, beside the update lock.
fn probe_pid_path(agent_dir: &Path) -> std::path::PathBuf {
    agent_dir.join("update").join("probe.pid")
}

/// The pid file's line for the probe: its pid, then its start time. A pid alone is what a run writes when the
/// start time cannot be read, and reads as no probe, because a recycled pid cannot be told from its probe without it.
fn probe_record(pid: u32) -> String {
    match frank_proc::process_groups::start_time(pid as i32) {
        Some(started) => format!("{pid} {started}"),
        None => pid.to_string(),
    }
}

/// Waits while the probe the previous run started is alive. That run wrote its pid and start time before it released
/// the lock, so the lock holder reads them here. A missing or unreadable file, or one without a start time, means no probe.
fn wait_for_previous_probe(agent_dir: &Path) {
    let Ok(text) = fs::read_to_string(probe_pid_path(agent_dir)) else {
        return;
    };
    let mut fields = text.split_whitespace();
    let pid = fields.next().and_then(|field| field.parse::<i32>().ok());
    let started = fields.next().and_then(|field| field.parse::<u64>().ok());
    let (Some(pid), Some(started)) = (pid, started) else {
        return;
    };
    if !probe_alive(pid, started) {
        return;
    }
    println!("frank update: waiting for the previous probes (pid {pid}) to finish");
    while probe_alive(pid, started) {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Whether the recorded probe still runs: its pid is alive and is still the process that started at `started`.
/// A pid that a different process has taken reads as dead, so the wait never follows an unrelated process.
fn probe_alive(pid: i32, started: u64) -> bool {
    frank_proc::process_groups::process_alive(pid)
        && frank_proc::process_groups::start_time(pid) == Some(started)
}

/// The `--check` report. Behind and differing both exit 1, because a script gating on the check
/// only has to know that the installed build is not the fetched one.
fn report(target: &Update, fetched: &update::Fetched, old: &str) -> u8 {
    let reference = format!("{}/{}", target.remote, target.branch);
    if !fetched.stale() {
        println!("{old} is up to date with {reference}");
        return 0;
    }
    // A build is needed only when a build input changed between the installed build and the fetched commit.
    if let Some(installed) = &fetched.installed {
        match update::build_inputs_changed(target, &installed.sha, &fetched.sha) {
            Ok(false) => {
                println!(
                    "no build input changed between {} and {}: the installed build covers {reference}, so no build is needed",
                    installed.sha, fetched.sha
                );
                return 0;
            }
            Ok(true) => {}
            Err(error) => eprintln!("frank: {error:#}"),
        }
    }
    match fetched.behind {
        Some(behind) => println!(
            "{old} is {behind} commits behind {reference} ({})",
            fetched.sha
        ),
        None => println!("{old} differs from {reference} ({})", fetched.sha),
    }
    println!(
        "a build is needed for {}: `frank update` builds and installs it",
        fetched.sha
    );
    1
}

/// Whether this process is a lane's, whose tool shells carry the daemon's socket variable: a lane never installs.
/// Prints the refusal when it is.
fn refused_in_lane() -> bool {
    let refused = std::env::var_os(LANE_DAEMON_SOCKET_ENV).is_some_and(|socket| !socket.is_empty());
    if refused {
        eprintln!(
            "frank: {LANE_DAEMON_SOCKET_ENV} is set, so this is a lane and it installs nothing; run frank update from a person's shell"
        );
    }
    refused
}

fn refuse(error: &anyhow::Error) -> u8 {
    let text = format!("{error:#}");
    eprintln!("frank: {text}");
    if text.contains("update.repo") { 2 } else { 1 }
}

/// Starts the per-build recorder, the `update.buildMetricsScript` script in the update worktree, as a
/// detached background job after a successful install. Nothing waits on it and every error from it
/// is dropped, so it cannot slow or fail the install (AGENTS.md rule 16). Its output appends to
/// `data/build-metrics.log` under the agent directory, or is dropped when that file cannot open.
fn spawn_build_recorder(target: &Update, agent_dir: &Path, sha: &str, prev: &str) {
    if target.build_metrics_script.is_empty() {
        return;
    }
    let script = target.worktree.join(&target.build_metrics_script);
    if !script.exists() {
        return;
    }
    let _ = frank_fs::durable_write::create_private_dir(&agent_dir.join("data"));
    let log = agent_dir.join("data").join("build-metrics.log");
    let (stdout, stderr) = match OpenOptions::new().create(true).append(true).open(&log) {
        Ok(file) => match file.try_clone() {
            Ok(clone) => (Stdio::from(file), Stdio::from(clone)),
            Err(_) => (Stdio::null(), Stdio::null()),
        },
        Err(_) => (Stdio::null(), Stdio::null()),
    };
    // The recorder starts in the agent directory, not the caller's: `frank update` can run from a
    // directory a worktree cleanup removes during the build, and a child started there fails every
    // step. The script reads FRANK_CODING_AGENT_DIR, so the child is told the same absolute
    // directory it runs in.
    let mut command = Command::new("/bin/sh");
    command
        .current_dir(agent_dir)
        .env("FRANK_CODING_AGENT_DIR", agent_dir)
        .arg(&script)
        .args(["--build", sha, "--prev", prev])
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    // A new session, so the bash tool's group teardown (a landing runs `frank update`) cannot kill it.
    // SAFETY: `lead_session` touches only this child's session, before it execs.
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            frank_proc::process_groups::lead_session()?;
            Ok(())
        });
    }
    let _ = command.spawn();
}

/// Probes the daemon this install leaves running and prints one line when it runs another build.
/// A daemon that does not answer, or a runtime that does not start, prints nothing. The probe runs
/// on its own thread: `frank update` is called from the CLI's async main, where a runtime cannot
/// block on another runtime.
/// Prints the live daemon's build when it differs from the installed one, and returns whether the daemon refused
/// its reload: then the refusal line from daemon.log is printed too. Read-only on the log.
fn print_live_build(
    paths: &DaemonPaths,
    sha: &str,
    probe: fn(&Path) -> Option<DaemonStatus>,
) -> bool {
    let socket = paths.socket();
    let probed = std::thread::spawn(move || probe(&socket));
    let Ok(Some(status)) = probed.join() else {
        return false;
    };
    if frank_rpc::daemon::same_build(&status.build, sha) {
        return false;
    }
    match last_reload_decision(&paths.log()).filter(|line| line.contains("reload refused")) {
        Some(line) => {
            println!(
                "running frank-daemon (pid {}) still runs build {}; the installed build is {sha}. It refused its reload:",
                status.pid, status.build
            );
            println!("{line}");
            println!(
                "fix that settings file and the daemon reloads onto the installed build by itself, or run `frank daemon reload` once it is fixed. If the file is right for the installed build and only the running one refuses it, `frank daemon reload --force` reloads anyway."
            );
            true
        }
        None => {
            println!(
                "running frank-daemon (pid {}) still runs build {}; the installed build is {sha}. frank daemon reload moves it now.",
                status.pid, status.build
            );
            false
        }
    }
}

/// The newest part of daemon.log that `last_reload_decision` reads. The daemon rotates the file at
/// `daemon.logMaxBytes`; this bounds the read, it is not a setting.
const LOG_TAIL_BYTES: u64 = 256 * 1024;

/// The line every daemon start writes, and the lines a reload decision writes: a refused settings check, or a
/// reload that went ahead.
const START_LINE: &str = "frank-daemon: ready pid";
const DECISIONS: [&str; 4] = [
    "reload refused",
    "reload argv rebuilt",
    "reload keeps the current argv",
    "reload check failed, reload forced",
];

/// The newest reload decision the running daemon wrote. The scan goes back from the end of the log tail and stops
/// at its start line, so a decision an earlier daemon made is not reported, and a later reload that went ahead
/// supersedes a refusal.
pub fn last_reload_decision(log: &std::path::Path) -> Option<String> {
    let tail = read_tail(log, LOG_TAIL_BYTES).ok()?;
    tail.lines()
        .rev()
        .take_while(|line| !line.contains(START_LINE))
        .find(|line| DECISIONS.iter().any(|mark| line.contains(mark)))
        .map(str::to_owned)
}

/// The last `bytes` of `path`, from its first whole line. A file shorter than that is read whole.
fn read_tail(path: &std::path::Path, bytes: u64) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let from = file.metadata()?.len().saturating_sub(bytes);
    file.seek(SeekFrom::Start(from))?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    Ok(if from == 0 {
        text.into_owned()
    } else {
        text.split_once('\n')
            .map_or_else(String::new, |(_, rest)| rest.to_owned())
    })
}

/// The version out of `frank <version> (<sha>)`, for a line that prints both once.
fn version_of(line: &str) -> &str {
    line.split_whitespace().nth(1).unwrap_or(line)
}

