//! The side panel as its own program, reading the daemon feed.
//!
//! Owns the page, JSON document and SSE stream this program serves. It owns no sessions, lanes or
//! providers. The document is built in the daemon, so the panel keeps answering after the chat
//! that started it has closed.
//!
//! The panel was lifted from an earlier codebase. The HTTP half is `frank_rpc::panel`, which this
//! program reuses unchanged.

pub mod portal;
pub mod settings;

pub use frank_panel_tabs as tabs;

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use frank_machine::process_log;
use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::daemon::{DaemonPaths, Limits, build_id};
use frank_rpc::panel::{PanelServer, ServeOptions, Site, ThemeCss};
use frank_rpc::protocol::ServerMsg;
use frank_machine::home_gone::Home;
use settings::{DaemonSettings, PanelSettings, Settings, agent_dir, load};

/// Serve the panel on `panel.listen` until the process is killed, its scratch or lane-scoped agent
/// directory is removed, or it has been idle for `panel.idleExitSecs`.
///
/// With no daemon the page still answers and `/panel.json` answers 503, exactly as it does before a
/// chat publishes its first document; the subscribe loop retries until a daemon appears.
pub fn run() -> Result<()> {
    let agent_dir = match agent_dir() {
        Ok(dir) => dir,
        Err(error) => {
            salvage(&format!("error: {error:#}"));
            return Err(error);
        }
    };
    let settings = match load(&agent_dir) {
        Ok(settings) => settings,
        Err(error) => {
            salvage(&format!("error: {error:#}"));
            return Err(error).context("reading settings");
        }
    };
    settings::install_settings(&settings);
    let daemon = &settings.daemon;
    let paths = match DaemonPaths::resolve(&daemon.dir, &agent_dir) {
        Ok(paths) => paths,
        Err(error) => {
            salvage(&format!("error: {error}"));
            return Err(error).context("resolving the daemon directory");
        }
    };
    open_log(&paths, daemon);
    let result = serve(&agent_dir, &settings, paths.socket());
    match &result {
        Ok(()) => process_log::note_exit("frank-panel", "quit"),
        Err(error) => process_log::note_exit("frank-panel", &format!("error: {error:#}")),
    }
    result
}

/// The page stylesheet as the settings and theme files on disk say now. Each call re-reads them.
/// A file that does not load yields `None`, so the page keeps its colours, and the reason is
/// logged once until it changes.
fn theme_css(agent_dir: PathBuf) -> ThemeCss {
    let failed = Mutex::new(String::new());
    Arc::new(move || {
        let css = load(&agent_dir).and_then(|settings| {
            tabs::web::page_css(
                settings.theme.as_deref(),
                &settings.chat.light_theme,
                &settings.chat.dark_theme,
                &agent_dir,
            )
        });
        let mut failed = failed.lock().unwrap_or_else(PoisonError::into_inner);
        match css {
            Ok(css) => {
                failed.clear();
                Some(css)
            }
            Err(error) => {
                let line = format!("frank-panel: theme: {error:#}");
                if *failed != line {
                    let _ = process_log::write_line(&line);
                    *failed = line;
                }
                None
            }
        }
    })
}

/// Bind the panel's HTTP server from its `[panel]` settings. A wildcard or unbindable `listen` is
/// an error the caller reports. `home` is the canonical agent directory `GET /panel/home` answers.
/// `theme` is the page's stylesheet, asked on each page load and once per `panel.sampleMs` on an
/// open event stream.
pub fn start_server(
    panel: &PanelSettings,
    home: String,
    theme: ThemeCss,
    site: Arc<dyn Site>,
) -> std::io::Result<PanelServer> {
    PanelServer::start(
        &panel.listen,
        ServeOptions {
            sample_ms: panel.sample_ms,
            history_points: panel.history_points,
            head_timeout: Duration::from_secs(panel.read_timeout_secs),
            write: Duration::from_secs(panel.write_timeout_secs),
            head_limit: panel.head_limit_bytes,
            max_connections: panel.max_connections,
            allowed_hosts: panel.allowed_hosts.clone(),
            accept_backoff: Duration::from_millis(panel.accept_backoff_ms),
            wake_timeout: Duration::from_millis(panel.wake_timeout_ms),
            home,
            theme,
            site,
            body_limit: panel.body_limit_bytes,
            hosts_any_port: panel.phone,
        },
    )
}

/// The spawner names the log in `FRANK_PANEL_LOG` and then drops stderr. A failure before
/// [`open_log`] still has to land in that file, or the chat's "see panel.log" names an empty one.
fn salvage(reason: &str) {
    let Some(path) = std::env::var_os("FRANK_PANEL_LOG") else {
        return;
    };
    let log_max_bytes = Limits::default().log_max_bytes;
    if process_log::open(Path::new(&path), log_max_bytes).is_err() {
        return;
    }
    process_log::install_panic_hook("frank-panel");
    process_log::note_exit("frank-panel", reason);
}

fn open_log(paths: &DaemonPaths, daemon: &DaemonSettings) {
    let path = paths.dir().join(&daemon.panel_log_file);
    if process_log::open(&path, daemon.log_max_bytes).is_err() {
        return;
    }
    process_log::install_panic_hook("frank-panel");
    let cwd = std::env::current_dir()
        .map(|dir| dir.display().to_string())
        .unwrap_or_else(|_| "-".to_owned());
    let _ = process_log::write_line(&process_log::start_line(
        "frank-panel",
        std::process::id(),
        build_id().sha,
        "none",
        &cwd,
    ));
}

fn serve(agent_dir: &Path, settings: &Settings, socket: PathBuf) -> Result<()> {
    lease_generation();
    let panel = &settings.panel;
    let argv_max = settings.chat.exit_sender_argv_max_chars;
    // Read before the server starts, so an install during startup still reads as a change.
    let watch = match start_watch() {
        Ok(watch) => {
            remember_installed_path(&watch.0);
            Some(watch)
        }
        Err(error) => {
            let line = format!("frank-panel: binary watch not started: {error}");
            eprintln!("{line}");
            let _ = process_log::write_line(&line);
            None
        }
    };
    let home = Home::watch(agent_dir, agent_dir);
    let canonical = std::fs::canonicalize(agent_dir).unwrap_or_else(|_| agent_dir.to_path_buf());
    let portal = portal::open(agent_dir, socket.clone(), settings)
        .context("[portal] cannot open the portal")?;
    let server = start_server(
        panel,
        canonical.to_string_lossy().into_owned(),
        theme_css(agent_dir.to_path_buf()),
        portal::site(&portal),
    )
    .context("[panel] cannot start the side panel")?;
    let bound: Option<std::net::SocketAddr> = server
        .url()
        .strip_prefix("http://")
        .and_then(|rest| rest.strip_suffix('/'))
        .and_then(|rest| rest.parse().ok());
    portal.bound_listen.publish(bound);
    for tab in portal::TABS {
        if let Some(start) = tab.start {
            start(&portal);
        }
    }
    println!("panel: {}", server.url());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .enable_io()
        .build()
        .context("starting the panel's runtime")?;
    let retry = Duration::from_millis(panel.retry_ms);
    let idle_exit = Duration::from_secs(panel.idle_exit_secs);
    let poll = Duration::from_millis(panel.abandoned_poll_ms);
    let probe_timeout = Duration::from_secs(panel.read_timeout_secs);
    let outcome = runtime.block_on(async {
        tokio::select! {
            () = follow(&server, &portal, &socket, retry) => Outcome::FeedEnded,
            reason = next_stop(argv_max) => Outcome::Stop(reason),
            reason = abandoned(&server, home, idle_exit, poll) => Outcome::Stop(reason),
            exe = upgrade(watch, poll, probe_timeout) => Outcome::Upgrade(exe),
        }
    });
    match outcome {
        Outcome::FeedEnded => Ok(()),
        Outcome::Stop(reason) => {
            // An answer still being written is waited for, up to the bound, as the reload does.
            wait_for_posts(&portal, Duration::from_secs(panel.write_timeout_secs));
            stop(&reason)
        }
        Outcome::Upgrade(exe) => {
            // The server is not dropped: its threads and open streams close with the exec, and the new
            // image binds `panel.listen` again. An answer still being written is waited for, up to the bound.
            wait_for_posts(&portal, Duration::from_secs(panel.write_timeout_secs));
            let _ = process_log::flush();
            let error = exec_onto(&exe);
            Err(anyhow::anyhow!("exec {} failed: {error}", exe.display()))
        }
    }
}

/// What ended the wait in [`serve`].
enum Outcome {
    FeedEnded,
    Stop(String),
    Upgrade(PathBuf),
}

/// Waits, up to `bound`, until no POST is being answered. Returns at once when none is.
fn wait_for_posts(portal: &portal::Portal, bound: Duration) {
    const POLL_MS: u64 = 10;
    let deadline = Instant::now() + bound;
    while portal.posting.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(POLL_MS));
    }
}

/// The installed file whose replacement means a new panel: the stable entry in a generation
/// install, or this process's own path otherwise.
fn watch_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("resolve the running executable: {error}"))?;
    Ok(stable_launcher(&exe).unwrap_or(exe))
}

/// The stable launcher for a binary inside a generation: `<prefix>/.frank-install/generations/<id>/<name>`
/// becomes `<prefix>/<name>`, the entry `publish` links through `.frank-install/current`, so repointing
/// `current` changes what the launcher resolves to without touching the running file. `None` outside a
/// generation, where the running path is already the stable one.
fn stable_launcher(binary: &Path) -> Option<PathBuf> {
    let name = binary.file_name()?;
    let root = install_root(binary.parent()?)?;
    Some(root.parent()?.join(name))
}

/// The `.frank-install` directory a generation directory `<root>/generations/<id>` sits in, `None` when
/// `generation` has no such shape.
fn install_root(generation: &Path) -> Option<&Path> {
    let generations = generation.parent()?;
    let root = generations.parent()?;
    if generations
        .file_name()
        .is_none_or(|part| part != "generations")
    {
        return None;
    }
    if root.file_name().is_none_or(|part| part != ".frank-install") {
        return None;
    }
    Some(root)
}

/// Leases the install generation this process runs from, so an install's prune keeps it while the
/// panel runs. The exec after a self-replace re-runs `serve`, which leases the new generation and
/// drops this pid's lease on the old one. Nothing is leased outside a generation install. A failure
/// warns and the panel runs on.
fn lease_generation() {
    if let Err(error) = try_lease_generation() {
        let line = format!("frank-panel: generation not leased: {error:#}");
        eprintln!("{line}");
        let _ = process_log::write_line(&line);
    }
}

fn try_lease_generation() -> Result<()> {
    let exe = std::env::current_exe().context("resolve the running executable")?;
    let exe = std::fs::canonicalize(&exe).context("canonicalize the running executable")?;
    let Some(dir) = exe.parent() else {
        return Ok(());
    };
    let Some(generations) = dir.parent() else {
        return Ok(());
    };
    if install_root(dir).is_none() {
        return Ok(());
    }
    let generations =
        std::fs::canonicalize(generations).context("canonicalize the generations directory")?;
    frank_machine::generation_lease::lease_in(dir, &generations)?;
    Ok(())
}

/// A file's identity through symlinks: device, inode, length, modification time and change time,
/// so a new generation or a renamed copy reads as a change and an edit in place moves it too.
type Fingerprint = (u64, u64, u64, i64, i64, i64, i64);

fn read_fingerprint(path: &Path) -> io::Result<Fingerprint> {
    let metadata = std::fs::metadata(path)?;
    Ok((
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    ))
}

/// The watched path and its fingerprint at start.
fn start_watch() -> Result<(PathBuf, Fingerprint), String> {
    let path = watch_path()?;
    let fingerprint =
        read_fingerprint(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    Ok((path, fingerprint))
}

/// The installed binary the watch follows, remembered when the watch starts.
static INSTALLED: OnceLock<PathBuf> = OnceLock::new();

/// The installed sha and when it was probed. A request reads it for [`INSTALLED_SHA_TTL`] before it probes again.
static INSTALLED_SHA: Mutex<Option<(Option<String>, Instant)>> = Mutex::new(None);

const INSTALLED_SHA_TTL_SECS: u64 = 30;
const INSTALLED_SHA_TTL: Duration = Duration::from_secs(INSTALLED_SHA_TTL_SECS);

/// Remembers the installed binary the watch follows, so [`installed_sha_now`] probes that same file.
pub(crate) fn remember_installed_path(path: &Path) {
    let _ = INSTALLED.set(path.to_path_buf());
}

/// The clean sha of the installed Frank build, `None` when the watched path is unknown or its probe
/// fails. Probed at most once per [`INSTALLED_SHA_TTL`].
pub(crate) fn installed_sha_now() -> Option<String> {
    let mut cache = INSTALLED_SHA.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((sha, _)) = cache.as_ref().filter(|(_, at)| at.elapsed() < INSTALLED_SHA_TTL) {
        return sha.clone();
    }
    let sha = INSTALLED
        .get()
        .and_then(|path| probe_version(path).ok())
        .and_then(|line| version_sha(&line).map(|sha| clean_sha(sha).to_owned()));
    *cache = Some((sha.clone(), Instant::now()));
    sha
}

/// Re-execs this process onto a replaced installed binary. The fingerprint is consumed on every
/// change, so a file that fails its probe is not retried until it changes again; a file of the same
/// build is not run. Resolves to the candidate physical path once it has passed its probe and the
/// watched path still names it.
async fn upgrade(
    watch: Option<(PathBuf, Fingerprint)>,
    poll: Duration,
    probe_timeout: Duration,
) -> PathBuf {
    let (path, mut fingerprint) = match watch {
        Some(watch) => watch,
        None => std::future::pending::<(PathBuf, Fingerprint)>().await,
    };
    loop {
        tokio::time::sleep(poll).await;
        let Ok(now) = read_fingerprint(&path) else {
            continue;
        };
        if now == fingerprint {
            continue;
        }
        fingerprint = now;
        let candidate = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        let probe = tokio::time::timeout(
            probe_timeout,
            tokio::task::spawn_blocking({
                let candidate = candidate.clone();
                move || probe_version(&candidate)
            }),
        )
        .await;
        let reason = match probe {
            Ok(Ok(Ok(line))) => match version_sha(&line) {
                Some(sha) if clean_sha(sha) != clean_sha(build_id().sha) => {
                    if read_fingerprint(&path).ok() == Some(now)
                        && std::fs::canonicalize(&path).ok().as_deref() == Some(candidate.as_path())
                    {
                        let line =
                            format!("frank-panel: reload onto {} ({sha})", candidate.display());
                        eprintln!("{line}");
                        let _ = process_log::write_line(&line);
                        return candidate;
                    }
                    continue;
                }
                Some(_) => continue,
                None => format!(
                    "{} --version printed {line:?}, not a frank-panel build line",
                    candidate.display()
                ),
            },
            Ok(Ok(Err(error))) => error,
            Ok(Err(error)) => {
                format!("the probe task for {} failed: {error}", candidate.display())
            }
            Err(_) => format!(
                "{} --version timed out after {}s",
                candidate.display(),
                probe_timeout.as_secs()
            ),
        };
        let line = format!(
            "frank-panel: installed binary {} not run: {reason}; still serving",
            candidate.display()
        );
        eprintln!("{line}");
        let _ = process_log::write_line(&line);
    }
}

/// Runs `exe --version` and returns its first stdout line when it is a `frank-panel` build line.
fn probe_version(exe: &Path) -> Result<String, String> {
    let output = Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot start {}: {error}", exe.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{} --version exited {}: {}",
            exe.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first = stdout.lines().next().unwrap_or("");
    if first.starts_with("frank-panel ") {
        Ok(first.to_owned())
    } else {
        Err(format!(
            "{} --version printed {first:?}, not a frank-panel version line",
            exe.display()
        ))
    }
}

/// The `<sha>` of a `frank-panel <version> (<sha>)` line, `None` for any other line.
fn version_sha(line: &str) -> Option<&str> {
    let (_, sha) = line.strip_prefix("frank-panel ")?.split_once(" (")?;
    let sha = sha.strip_suffix(')')?;
    (!sha.is_empty()).then_some(sha)
}

fn clean_sha(sha: &str) -> &str {
    sha.strip_suffix("-dirty").unwrap_or(sha)
}

/// Replaces this process with `exe`, keeping the pid, argv and environment. Returns only on failure.
fn exec_onto(exe: &Path) -> io::Error {
    use std::os::unix::process::CommandExt;
    let argv: Vec<_> = std::env::args_os().skip(1).collect();
    let mut command = Command::new(exe);
    command.args(argv);
    command.exec()
}

fn stop(reason: &str) -> ! {
    process_log::note_exit("frank-panel", reason);
    std::process::exit(0);
}

/// Resolves, with the reason, once nothing can want this panel any more.
async fn abandoned(
    server: &PanelServer,
    home: Option<Home>,
    idle_exit: Duration,
    poll: Duration,
) -> String {
    loop {
        tokio::time::sleep(poll).await;
        if home.as_ref().is_some_and(Home::gone) {
            // Not `note_exit`: the process log lives under the directory and would recreate it.
            eprintln!("frank-panel: exit: the agent directory was removed");
            std::process::exit(0);
        }
        if server.idle_for().is_some_and(|idle| idle >= idle_exit) {
            return format!("no daemon and no HTTP client for {}s", idle_exit.as_secs());
        }
    }
}

async fn next_stop(argv_max: usize) -> String {
    use tokio::signal::unix::{SignalKind, signal};
    // Before tokio's handlers: tokio chains to a recorder installed first. The recorder is the
    // one frank-machine::process_log installs, so the stop reason can name the sending process.
    if let Err(error) = process_log::install_stop_sender() {
        let _ =
            process_log::write_line(&format!("frank-panel: stop-sender install failed: {error}"));
    }
    // A failed registration is not a signal. Returning a reason here made `serve` exit at
    // startup and log a stop that never arrived.
    let Ok(mut terminate) = signal(SignalKind::terminate()) else {
        std::future::pending().await
    };
    let Ok(mut interrupt) = signal(SignalKind::interrupt()) else {
        terminate.recv().await;
        return process_log::stop_exit_reason(true, argv_max);
    };
    tokio::select! {
        _ = terminate.recv() => process_log::stop_exit_reason(true, argv_max),
        _ = interrupt.recv() => process_log::stop_exit_reason(false, argv_max),
    }
}

/// Subscribe, publish every document the daemon sends, and reconnect when it goes away. A daemon
/// that is not running, or one that does not speak `Subscribe` yet, is retried rather than fatal,
/// so the panel starts before the daemon and survives its restart. `retry` is the wait before each
/// next attempt. When a feed ends its document is cleared, so the page stops showing it as live.
pub async fn follow(server: &PanelServer, portal: &portal::Portal, socket: &Path, retry: Duration) {
    // The line of the outage announced last. Each cause is announced when it first appears, so a
    // cause that changes during an outage is announced too, and a repeat is not.
    let mut outage: Option<String> = None;
    loop {
        let error = feed(server, portal, socket, &mut outage).await;
        server.clear_feed();
        portal.feed.set(None);
        let line = match error {
            ClientError::NotRunning => format!(
                "frank-panel: daemon not running on {}; serving the page and retrying",
                socket.display()
            ),
            other => format!(
                "frank-panel: daemon feed on {} failed: {other}; serving the page and retrying",
                socket.display()
            ),
        };
        if outage.as_deref() != Some(line.as_str()) {
            eprintln!("{line}");
            let _ = process_log::write_line(&line);
            outage = Some(line);
        }
        tokio::time::sleep(retry).await;
    }
}

/// One attempt: connect, subscribe, then publish each document until the feed ends. Asks for the
/// reply text of only the lanes an open page shows, and subscribes again when that set changes.
/// Returns why it ended. Clears `outage` once a document arrives.
async fn feed(
    server: &PanelServer,
    portal: &portal::Portal,
    socket: &Path,
    outage: &mut Option<String>,
) -> ClientError {
    let mut client = match UnixClient::connect(socket).await {
        Ok(client) => client,
        Err(error) => return error,
    };
    let mut viewed = server.viewed_lanes();
    let lanes = viewed.borrow_and_update().clone();
    if let Err(error) = client.subscribe_viewed(true, Some(lanes)).await {
        return error;
    }
    loop {
        // `next_msg` is cancel safe, so a change of the set never loses a message half received.
        let message = tokio::select! {
            message = client.next_msg() => message,
            Ok(()) = viewed.changed() => {
                let lanes = viewed.borrow_and_update().clone();
                if let Err(error) = client.subscribe_viewed(true, Some(lanes)).await {
                    return error;
                }
                continue;
            }
        };
        match message {
            Ok(Some(ServerMsg::Feed { state })) => {
                // Back once a document arrives: a feed that fails right after its subscribe is still the outage.
                if outage.take().is_some() {
                    eprintln!("frank-panel: daemon back on {}", socket.display());
                }
                let state = Arc::new(*state);
                portal.feed.set(Some(Arc::clone(&state)));
                portal::calls::noticed(portal, &state);
                server.publish((*state).clone());
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return ClientError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the daemon closed the feed",
                ));
            }
            Err(error) => return error,
        }
    }
}
