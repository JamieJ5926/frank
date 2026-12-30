//! `frank daemon start|status|stop|restart`: the operator surface on the one daemon.
//!
//! Source: old Frank `crates/frank_cli/src/daemon_cmd.rs` (1840 lines), only the start, stop,
//! status and foreground paths. The run admission, attach, ps, nudge and landing commands are
//! later PRs, and the paths come from `daemon.dir` rather than a fixed home directory.

use frank_settings::bash::BashSettings;
use frank_settings::daemon::DaemonSettings;
use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use frank_runtime::runtime::setup::Setup;
use frank_rpc::client::UnixClient;
use frank_rpc::daemon::{DaemonPaths, LANE_DAEMON_SOCKET_ENV, Limits, paused};

use crate::daemon_out;
use crate::daemon_pause::{StopGate, stop_gate};
use crate::daemon_probe;
use crate::daemon_service;
use crate::daemon_spawn::{self, ForegroundStart};
use crate::daemon_stop;
use crate::limits::limits;
use crate::session_ctl::{self, InstalledVersion};

/// The one line a start prints when a daemon already serves the directory. A daemon on another
/// build stands, whatever build this client is: the message names both and sends the operator to
/// `frank daemon restart`, the one command that replaces a running daemon.
fn already_running_line(pid: u32, build: &str) -> String {
    match daemon_spawn::wanted_build() {
        Some(mine) if mine != build => format!("daemon already running {pid} (build {build}); this is build {mine}; use frank daemon restart to replace it"),
        _ => format!("daemon already running {pid}"),
    }
}

/// One `frank daemon` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonCmd {
    /// Start the daemon, or report the one already running. `safe` starts it on the safe floor.
    Start { foreground: bool, safe: bool },
    /// Print the running daemon's pid, build, uptime and socket. `json` prints them as one object.
    Status { json: bool },
    /// Ask the daemon to drain and exit.
    Stop { force: bool },
    /// Reload a running daemon onto the installed build in place; with none answering, start one.
    Restart,
    /// Stop new lane starts: write the pause marker; running lanes keep running. `cancel` also cancels them.
    Pause { cancel: bool },
    /// Lift the pause marker; starts nothing by itself.
    Resume,
    /// Print the daemon restarts recorded in `daemon.log`.
    Log { restarts: bool },
    /// Write and load the service unit that restarts the daemon after a crash only.
    InstallService,
}

/// The pid of the daemon the chat would attach to, or `None` when none runs. It is the daemon that
/// answers on the chat's socket, or else the one holding the lifetime lock. The chat's settings name
/// the socket, the same load a chat makes. A `--safe` run asks this before it prints its floor line:
/// a running daemon keeps its own settings and profile.
pub async fn answering_daemon(trust_override: Option<bool>) -> Result<Option<u32>, String> {
    let setup = Setup::load(trust_override).map_err(|error| format!("{error:#}"))?;
    let daemon = setup.loaded.settings.get::<DaemonSettings>();
    let paths = DaemonPaths::resolve(&daemon.dir, &setup.agent_dir)
        .map_err(|error| format!("daemon.dir: {error}"))?;
    // The lifetime lock also names a daemon that is still starting or answers too slowly for the
    // probe; the probe alone would miss it and the run would then attach to it. A draining holder
    // admits no session: the chat waits it out and starts its own, so it is not named here.
    if let Some(status) = daemon_spawn::probe(&paths.socket()).await {
        return Ok(Some(status.pid));
    }
    Ok(daemon_spawn::holder(&paths)
        .filter(|holder| !holder.draining)
        .map(|holder| holder.pid))
}

/// Run one subcommand with the settings the global layer resolves. Project settings may not move
/// the daemon, so this reads the global-only load, the same layer `frank config show` prints the
/// `daemon.*` keys from.
pub async fn run<V: InstalledVersion + 'static>(cmd: DaemonCmd, trust_override: Option<bool>) -> ExitCode {
    // The CLI preflight engages the floor without a word, so announce it here even when it is already
    // on. A last-good floor was announced by `frank --safe --last-good`.
    if matches!(cmd, DaemonCmd::Start { safe: true, .. }) && !frank_settings::safe::last_good() {
        match frank_settings::safe::Floor::start(false) {
            Ok(floor) => eprintln!("frank: {}", floor.line()),
            Err(error) => {
                eprintln!("frank: {error:#}");
                return ExitCode::FAILURE;
            }
        }
    }
    let setup = match frank_runtime::runtime::setup::Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => {
            eprintln!("frank: {error:#}");
            if matches!(cmd, DaemonCmd::Start { safe: false, .. }) {
                eprintln!(
                    "frank daemon start --safe starts the daemon on built-in settings and the slim profile, ignoring settings files; fix the key named above, then run frank daemon start again"
                );
            }
            return ExitCode::FAILURE;
        }
    };
    let settings = setup.global_only.settings.get::<DaemonSettings>().clone();
    let agent_dir = setup.agent_dir;
    let paths = match DaemonPaths::resolve(&settings.dir, &agent_dir) {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("frank: daemon.dir: {error}");
            return ExitCode::from(2);
        }
    };
    if matches!(cmd, DaemonCmd::Stop { .. } | DaemonCmd::Restart) {
        if let Some(line) = daemon_spawn::scratch_refusal(
            std::env::var_os(daemon_spawn::SCRATCH_ENV).as_deref(),
            paths.dir(),
        ) {
            eprintln!("frank: {line}");
            return ExitCode::FAILURE;
        }
    }
    let limits = limits(&setup.global_only.settings, &agent_dir);
    let timeout = Duration::from_millis(settings.start_timeout_ms);
    match cmd {
        DaemonCmd::Start { foreground, .. } => {
            if foreground {
                start_foreground(&paths, &limits, timeout).await
            } else {
                start(&paths, &limits, timeout).await
            }
        }
        DaemonCmd::Status { json } => status::<V>(&paths, &limits, timeout, json).await,
        DaemonCmd::Stop { force } => {
            let kill_grace = Duration::from_millis(setup.global_only.settings.get::<BashSettings>().kill_grace_ms);
            stop(&paths, &limits, force, kill_grace).await
        }
        DaemonCmd::Restart => restart(&paths, &limits, timeout, trust_override).await,
        DaemonCmd::Pause { cancel } => crate::daemon_pause::pause(&paths, cancel).await,
        DaemonCmd::Resume => crate::daemon_pause::resume(&paths).await,
        DaemonCmd::Log { restarts: _ } => crate::daemon_restarts::run(&paths.log()),
        DaemonCmd::InstallService => install_service(settings.service_restart_secs),
    }
}

fn install_service(restart_secs: u64) -> ExitCode {
    match daemon_service::install(restart_secs) {
        Ok(path) => daemon_out::code(
            daemon_out::line(format_args!(
                "frank: service installed at {}",
                path.display()
            )),
            ExitCode::SUCCESS,
        ),
        Err(error) => {
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn start(paths: &DaemonPaths, limits: &Limits, timeout: Duration) -> ExitCode {
    match daemon_spawn::start(paths, limits, timeout).await {
        Ok(started) if started.already => daemon_out::code(
            daemon_out::line(already_running_line(started.pid, &started.build)),
            ExitCode::SUCCESS,
        ),
        Ok(started) => daemon_out::code(
            daemon_out::line(format_args!("daemon ready {}", started.socket.display())),
            ExitCode::SUCCESS,
        ),
        Err(error) => {
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Run the daemon as the `frank-daemon` child that shares this terminal, and exit with its code.
async fn start_foreground(paths: &DaemonPaths, limits: &Limits, timeout: Duration) -> ExitCode {
    match daemon_spawn::start_foreground(paths, limits, timeout).await {
        Ok(ForegroundStart::AlreadyRunning { pid, build }) => {
            // This process supervises the daemon it found: a service manager that restarts on a
            // non-zero exit restarts it after a crash, and leaves it down after a stop on request.
            if let Err(error) =
                daemon_out::settle(daemon_out::line(already_running_line(pid, &build)))
            {
                eprintln!("frank: write stdout: {error}");
            }
            if daemon_spawn::wait_for_exit(paths, pid).await {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Ok(ForegroundStart::Started {
            socket, mut child, ..
        }) => {
            let written = daemon_out::line(format_args!("daemon ready {}", socket.display()));
            let write_failed = match daemon_out::settle(written) {
                Ok(()) => false,
                Err(error) => {
                    eprintln!("frank: write stdout: {error}");
                    true
                }
            };
            match tokio::task::spawn_blocking(move || child.wait()).await {
                Ok(Ok(status)) if write_failed && status.success() => ExitCode::FAILURE,
                Ok(Ok(status)) => ExitCode::from(status.code().unwrap_or(1) as u8),
                Ok(Err(error)) => {
                    eprintln!("frank: wait for daemon: {error}");
                    ExitCode::FAILURE
                }
                Err(error) => {
                    eprintln!("frank: daemon wait task failed: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Err(error) => {
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn status<V: InstalledVersion + 'static>(
    paths: &DaemonPaths,
    limits: &Limits,
    timeout: Duration,
    json: bool,
) -> ExitCode {
    let mut answering = daemon_probe::probe_within(paths, timeout).await;
    // A status probe is not an operator start: while an operator stop holds, a pending rollback must not resurrect the daemon (nor lift its marker via `start`).
    if answering.is_none() && !daemon_spawn::operator_stopped(paths) && daemon_spawn::roll_back_installed(paths).is_some() {
        if let Err(error) = daemon_spawn::start(paths, limits, timeout).await {
            eprintln!("frank: {error}");
            return ExitCode::FAILURE;
        }
        answering = daemon_probe::probe_within(paths, timeout).await;
    }
    match answering {
        Some(status) => {
            let paused_now = !json && paused(paths.dir());
            let draining = match paused_now {
                true => crate::daemon_pause::draining_lanes(&paths.socket()).await,
                false => None,
            };
            let written = crate::host::write_status(&status, json).and_then(|()| {
                if paused_now {
                    daemon_out::line(match draining {
                        Some(lanes) => format!("paused (draining {lanes} lanes)"),
                        None => "paused".to_owned(),
                    })
                } else {
                    Ok(())
                }
            });
            let written = match written {
                Ok(()) if !json => {
                    // The installed sha is read outside the deadline: it runs `frank --version`, which may take longer than the daemon's answer, and a dropped probe would keep running after the status printed.
                    let installed = session_ctl::installed_sha::<V>().await;
                    match tokio::time::timeout(
                        daemon_spawn::PROBE_TIMEOUT,
                        write_attached_chats(&paths.socket(), installed.as_deref()),
                    )
                    .await
                    {
                        Ok(written) => written,
                        Err(_) => {
                            eprintln!(
                                "frank: attached chats: no answer within the status probe's timeout"
                            );
                            Ok(())
                        }
                    }
                }
                other => other,
            };
            daemon_out::code(written, ExitCode::SUCCESS)
        }
        None => report_unanswering(paths),
    }
}

/// The build each attached chat runs, one line per chat, so `frank daemon status` shows which build
/// serves which session. It asks with `check` set, which restarts nothing. A daemon that names no
/// refresh capability (an older build) prints no chat lines, and a failed ask is one stderr line.
async fn write_attached_chats(socket: &Path, installed: Option<&str>) -> std::io::Result<()> {
    let mut client = match UnixClient::connect(socket).await {
        Ok(client) => client,
        Err(error) => {
            eprintln!("frank: attached chats: {error}");
            return Ok(());
        }
    };
    let negotiated = match client.hello().await {
        Ok(negotiated) => negotiated,
        Err(error) => {
            eprintln!("frank: attached chats: {error}");
            return Ok(());
        }
    };
    if frank_rpc::protocol::refresh_refusal(negotiated.minor, &negotiated.capabilities).is_some() {
        return Ok(());
    }
    match session_ctl::refresh_report(&mut client, None, true, true).await {
        Ok(chats) if chats.is_empty() => daemon_out::line("no attached chats"),
        Ok(chats) => session_ctl::write_chat_builds(&chats, installed),
        Err(error) => {
            eprintln!("frank: attached chats: {error}");
            Ok(())
        }
    }
}

/// The refusal line when this process runs inside the lane tools of the daemon at `socket`: a
/// lane may not stop or restart its own host. `None` when the host is another daemon or none.
fn lane_host_refusal(hosting_socket: Option<&OsStr>, socket: &Path) -> Option<String> {
    (hosting_socket? == socket.as_os_str()).then(|| format!("refused: this process runs inside lane tools of the daemon at {}; a lane may not stop its host", socket.display()))
}

async fn stop(paths: &DaemonPaths, limits: &Limits, force: bool, kill_grace: Duration) -> ExitCode {
    if let Some(line) = lane_host_refusal(
        std::env::var_os(LANE_DAEMON_SOCKET_ENV).as_deref(),
        &paths.socket(),
    ) {
        eprintln!("frank: {line}");
        return ExitCode::FAILURE;
    }
    let Some(holder) = daemon_spawn::holder(paths) else {
        eprintln!("daemon not running");
        return ExitCode::SUCCESS;
    };
    if let Err(error) = daemon_spawn::ensure_installed("stop the daemon", paths) {
        eprintln!("frank: {error}");
        return ExitCode::from(1);
    }
    let pid = holder.pid;
    let build = holder.build.clone();
    let draining = holder.draining;
    let lanes_running = daemon_spawn::running_lanes(paths).await;
    let lanes_text = match lanes_running {
        Some(count) => format!("{count} lanes running"),
        None => "lanes not counted".to_owned(),
    };
    eprintln!(
        "frank: stopping daemon pid {pid} (build {build}) at {}: {lanes_text}",
        paths.dir().display()
    );
    let stdin_is_tty = unsafe { libc::isatty(0) } != 0;
    let gate = stop_gate(lanes_running, draining, force, stdin_is_tty);
    let timeout = daemon_spawn::drain_budget(limits);
    match gate {
        StopGate::Wait => match request_stop_under_lock(paths, pid, &build, None).await {
            Ok(()) => wait_and_report(paths, pid, timeout).await,
            Err(code) => code,
        },
        StopGate::Ask if !confirm_stop() => {
            eprintln!("frank: daemon not stopped");
            ExitCode::from(2)
        }
        StopGate::Ask | StopGate::Signal => match request_stop_under_lock(paths, pid, &build, Some(force)).await {
            Ok(()) => signalled_and_report(paths, pid, timeout, force.then_some(kill_grace)).await,
            Err(code) => code,
        },
        StopGate::Refuse => {
            eprintln!(
                "frank: refusing to stop daemon pid {pid} at {}: {lanes_text}",
                paths.dir().display()
            );
            eprintln!(
                "run `frank daemon stop --force` to drain them, or run it from a terminal to be asked"
            );
            ExitCode::from(2)
        }
    }
}

/// Records the operator's stop, then sends its request, under the startup lock; the caller waits out the
/// drain without it. A client start rechecks the marker under that lock, so none spawns after the request.
/// `signal` is `None` to only wait, else whether the stop is forced. A busy lock means a start is
/// spawning: refuse, with nothing signalled and no marker written. A request that cannot be sent lifts the
/// marker it wrote.
async fn request_stop_under_lock(
    paths: &DaemonPaths,
    pid: u32,
    build: &str,
    signal: Option<bool>,
) -> Result<(), ExitCode> {
    let _startup = match daemon_spawn::try_lock_startup(paths) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!(
                "frank: refusing to stop daemon pid {pid} at {}: the daemon startup lock {} is held by a concurrent start; nothing was signalled and no stop marker was written",
                paths.dir().display(),
                paths.startup_lock().display()
            );
            return Err(ExitCode::FAILURE);
        }
        Err(error) => {
            eprintln!("frank: {error}");
            return Err(ExitCode::FAILURE);
        }
    };
    // A marker already there is an earlier stop's request, which the daemon may not yet report as
    // draining: a second SIGTERM would force-exit that drain, so only a forced stop signals again.
    let requested = daemon_spawn::operator_stopped(paths);
    let mut sent = if requested { Ok(()) } else { daemon_spawn::record_operator_stop(paths, build) };
    let signals = signal.is_some_and(|force| {
        force || !(requested || daemon_spawn::holder(paths).is_some_and(|holder| holder.draining))
    });
    if sent.is_ok() && signals {
        sent = signal_or_ask(paths, pid, libc::SIGTERM).await;
    }
    sent.map_err(|error| {
        eprintln!("frank: {error}");
        if !requested && let Err(error) = daemon_spawn::lift_operator_stop(paths) {
            eprintln!("frank: {error}");
        }
        ExitCode::FAILURE
    })
}

fn confirm_stop() -> bool {
    eprint!("stop it? [y/N] ");
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim(), "y" | "yes")
}

async fn wait_and_report(paths: &DaemonPaths, pid: u32, timeout: Duration) -> ExitCode {
    match daemon_spawn::wait_drained(paths, pid, timeout).await {
        Ok(()) => daemon_out::code(
            daemon_out::line(format_args!("daemon stopped {pid}")),
            ExitCode::SUCCESS,
        ),
        Err(error) => {
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

// The #118 caller timeout is 60s; the force escalation stays inside it.
const FORCE_STOP_CAP_SECS: u64 = 55;

/// Signal `pid` with `sig`; a pid this process may not signal (`EPERM`) is asked over its socket
/// with `ask_stop` instead. Other errors keep `signal_pid`'s message.
async fn signal_or_ask(paths: &DaemonPaths, pid: u32, sig: i32) -> Result<(), String> {
    match daemon_stop::signal_pid(pid, sig) {
        Ok(()) => Ok(()),
        Err(error) if error.contains("Operation not permitted") => {
            daemon_stop::ask_stop(&paths.socket(), pid)
                .await
                .map_err(|reason| format!("{error}; {reason}"))
        }
        Err(error) => Err(error),
    }
}

/// Bounded force escalation for `frank daemon stop --force`, after its request's SIGTERM: wait a slice, SIGTERM again
/// (a draining daemon force-exits on the second signal), wait a slice, then SIGKILL and wait out
/// the cap. A successor that takes the lock is reported, never signalled: every signal below
/// targets `pid` only, and only while that same pid still holds the lock.
async fn force_stop_pid(
    paths: &DaemonPaths,
    pid: u32,
    cap: Duration,
) -> Result<daemon_spawn::Stopped, String> {
    let started = Instant::now();
    let slice = cap / 3;
    match daemon_spawn::wait_released(paths, pid, slice).await {
        Ok(stopped) => return Ok(stopped),
        Err(error) if !daemon_spawn::holder(paths).is_some_and(|h| h.pid == pid) => {
            return Err(error);
        }
        Err(_) => {}
    }
    signal_or_ask(paths, pid, libc::SIGTERM).await?;
    match daemon_spawn::wait_released(paths, pid, slice).await {
        Ok(stopped) => return Ok(stopped),
        Err(error) if !daemon_spawn::holder(paths).is_some_and(|h| h.pid == pid) => {
            return Err(error);
        }
        Err(_) => {}
    }
    signal_or_ask(paths, pid, libc::SIGKILL).await?;
    let remaining = cap.saturating_sub(started.elapsed());
    daemon_spawn::wait_released(paths, pid, remaining).await
}

async fn signalled_and_report(
    paths: &DaemonPaths,
    pid: u32,
    timeout: Duration,
    forced: Option<Duration>,
) -> ExitCode {
    let stopped = if forced.is_some() {
        force_stop_pid(paths, pid, Duration::from_secs(FORCE_STOP_CAP_SECS)).await
    } else {
        daemon_spawn::wait_released(paths, pid, timeout).await
    };
    match stopped {
        Ok(stopped) => {
            // The stopped daemon can no longer end its lanes' tools, and may have exited, hung or been
            // killed without trying. A successor continues those lanes, so their tools are then its own.
            if let Some(grace) = forced
                && !matches!(stopped, daemon_spawn::Stopped::Serving { .. })
            {
                let ended = frank_proc::process_groups::end_lane_groups(&paths.groups(), pid as i32, grace);
                if ended > 0 {
                    eprintln!("frank: ended {ended} lane process groups");
                }
            }
            let mut text = format!("daemon stopped {}", stopped.stopped());
            if let daemon_spawn::Stopped::Serving {
                pid: new_pid,
                build,
                ..
            } = &stopped
            {
                text.push_str(&format!(
                    "\ndaemon pid {new_pid} on build {build} serves now"
                ));
            }
            daemon_out::code(daemon_out::line(format_args!("{text}")), ExitCode::SUCCESS)
        }
        Err(error) => {
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Who runs this restart's forced reload, for the daemon's log and handover: this process's pid, then the command.
fn requester() -> String {
    let command = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    format!("pid {}, command `frank {command}`", std::process::id())
}

/// The reload log the restart's forced reload reads its decision from.
struct RestartReloadLog;

impl session_ctl::ReloadLog for RestartReloadLog {
    fn last_reload_decision(log: &Path) -> Option<String> {
        frank_update::update_cmd::last_reload_decision(log)
    }
}

async fn restart(
    paths: &DaemonPaths,
    limits: &Limits,
    timeout: Duration,
    trust_override: Option<bool>,
) -> ExitCode {
    if let Some(line) = lane_host_refusal(
        std::env::var_os(LANE_DAEMON_SOCKET_ENV).as_deref(),
        &paths.socket(),
    ) {
        eprintln!("frank: {line}");
        return ExitCode::FAILURE;
    }
    // A running daemon execs in place onto the installed build (`update.binDir`) through the reload RPC: same pid,
    // listener kept, so the socket is never unserved. A refused reload is returned with its cause; it does not fall
    // through to a stop, which would leave the socket unserved. Only when none answers is it started.
    if daemon_spawn::probe(&paths.socket()).await.is_some() {
        return match session_ctl::reload::<RestartReloadLog>(trust_override, true, true, Some(requester()))
            .await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("frank: {error:#}");
                ExitCode::FAILURE
            }
        };
    }
    let budget = daemon_spawn::drain_budget(limits);
    if let Err(error) =
        daemon_spawn::stop_running(paths, daemon_spawn::Stop::Handover, budget).await
    {
        eprintln!("frank: {error}");
        return ExitCode::FAILURE;
    }
    match daemon_spawn::start(paths, limits, timeout).await {
        Ok(started) if started.already => daemon_out::code(
            daemon_out::line(format_args!("daemon already running {}", started.pid)),
            ExitCode::SUCCESS,
        ),
        Ok(started) => {
            let written = daemon_out::line(format_args!("daemon restarted {}", started.pid))
                .and_then(|()| {
                    daemon_out::line(format_args!("daemon ready {}", started.socket.display()))
                });
            daemon_out::code(written, ExitCode::SUCCESS)
        }
        Err(error) => {
            eprintln!("frank: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Name a daemon that holds the lock but does not answer this client, or say none runs. Exit 1
/// either way: its status could not be read.
pub fn report_unanswering(paths: &DaemonPaths) -> ExitCode {
    match daemon_spawn::holder(paths) {
        Some(holder) if holder.draining => eprintln!(
            "daemon pid {} on build {} is draining its running work and exits when it is done; `frank daemon start` waits `daemon.startTimeoutMs` for it and reports when the drain outlives that",
            holder.pid, holder.build
        ),
        Some(holder) => eprintln!(
            "daemon pid {} on build {} is running but does not answer this client (another protocol or hung); `frank daemon stop` stops it",
            holder.pid, holder.build
        ),
        None => eprintln!("daemon not running: `frank daemon start` starts it"),
    }
    if paused(paths.dir()) {
        eprintln!("paused");
    }
    ExitCode::FAILURE
}

