//! `frank mcp list`: connects every enabled MCP server from the global `mcp.json` and, when the
//! project is trusted, from the project's, prints each server's state and tools, and stops every
//! server it started before it returns, also when SIGHUP, SIGINT or SIGTERM ends the run early.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use frank_config::app::{AppDoc, McpConfig};
use frank_extensions::extension::{RegistryEnv, StartedPieces};
use frank_mcp::mcp::client::{McpClient, effective_timeout};
use frank_mcp::mcp::mask::{Mask, resolved_values};
use frank_mcp::mcp::config::{
    self, ExtScope, LoadedMcpConfig, McpExposure, McpServerEntry, McpTransport, PluginMcp,
};
use frank_mcp::mcp::oauth::{self, AuthState};
use frank_mcp::mcp::{ConnectTarget, ServerState, connect_within, join_failure};
use frank_settings::eval::ExtensionsSettings;
use frank_settings::mcp::McpSettings;
use frank_settings::secrets::SecretsSettings;
use frank_settings::Settings;
use frank_mcp::supervisor::ChildrenConfig;
use frank_mcp::supervisor::{ChildKey, ChildState, ChildStatus, SupervisorHandle};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// The root session id `frank mcp list` connects under. The command runs without a session, so a
/// frank row is scoped to this fixed id.
const ROOT_SESSION_ID: &str = "mcp-list";

/// One server's report: its config entry, its state, the tool names it listed, and how many times
/// the supervisor restarted it.
struct Row {
    entry: McpServerEntry,
    state: ServerState,
    tools: Vec<String>,
    restarts: u32,
    /// The running server's pid, when the supervisor reports it ready.
    pid: Option<u32>,
    /// What connecting resolved the `env` or `headers` values to, to keep out of its texts.
    resolved: Vec<String>,
    /// The row's OAuth grant, when it asks for one or has one stored.
    auth: Option<AuthState>,
    /// Keeps the connection open until `Report::close` drops the row, and answers the row's
    /// diagnostics while it is open. `close` drops the rows before `stop_all`, so each server sees
    /// its stdin close (EOF) before the stop order.
    client: Option<McpClient>,
}

/// What `text` produced: the report, or the exit code of an interrupt that ended the connects first.
pub enum Listing {
    Report(Report),
    Interrupted(u8),
}

#[derive(Clone, Copy)]
pub enum PieceOwner {
    /// `frank mcp list` starts the enabled pieces and holds them until `close`.
    Report,
    /// The chat already started its pieces. This call starts none.
    Chat,
}

/// One `frank mcp list` report with the servers that produced it still running. Callers print
/// `text` and then `close` it, so the report is on screen before the stop order starts.
pub struct Report {
    text: String,
    failed: bool,
    rows: Vec<Row>,
    pieces: Option<StartedPieces>,
    supervisor: Arc<SupervisorHandle>,
}

impl Report {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    pub fn warnings(&self) -> Vec<String> {
        self.pieces
            .as_ref()
            .map(|pieces| pieces.warnings().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// Stops every server and bundled piece this report started. The clients' stdin closes first,
    /// then the stop order.
    pub async fn close(self) {
        drop(self.rows);
        drop(self.pieces);
        self.supervisor.stop_all().await;
    }
}

pub struct ListSetup<'a> {
    pub agent_dir: &'a Path,
    pub cwd: &'a Path,
    pub trusted: bool,
    pub app: &'a AppDoc,
    pub children: &'a ChildrenConfig,
    pub settings: &'a Settings,
    pub spill_dir: &'a Path,
    pub plugins: &'a [PluginMcp],
}

impl ListSetup<'_> {
    fn project_config(&self) -> Option<PathBuf> {
        self.trusted.then(|| self.cwd.join(&self.app.project_config_dir))
    }
}

/// Exit code is 1 when a config error was reported or an enabled server did not connect. A
/// signal while connecting stops every server, prints nothing and exits with 128 plus the signal.
/// The handlers go in before the settings load, so a stop signal during the load is caught.
pub async fn run(
    setup: &ListSetup<'_>,
    json: bool,
    interrupt: impl Future<Output = u8>,
    print_warnings: &dyn Fn(&[String]),
) -> Result<ExitCode> {
    Ok(
        match text(setup, json, PieceOwner::Report, interrupt).await? {
            Listing::Interrupted(code) => ExitCode::from(code),
            Listing::Report(report) => {
                let warnings = report.warnings();
                print_warnings(&warnings);
                print!("{}", report.text());
                let failed = report.failed();
                report.close().await;
                if failed {
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            }
        },
    )
}

/// The `frank mcp list` report. `interrupt` resolves with the exit code of a signal that ends
/// the run while the servers connect.
pub async fn text(
    setup: &ListSetup<'_>,
    json: bool,
    owner: PieceOwner,
    interrupt: impl Future<Output = u8>,
) -> Result<Listing> {
    let hook_timeout_ms = setup
        .settings
        .get::<ExtensionsSettings>()
        .hook_timeout_ms;
    let LoadedMcpConfig {
        servers, errors, ..
    } = config::load(
        setup.agent_dir,
        setup.project_config().as_deref(),
        setup.plugins,
        &setup.app.mcp,
    );
    let configured = servers.clone();
    let file_name = &setup.app.mcp.config_file;
    let project_file = shell_cwd(setup.cwd)
        .join(&setup.app.project_config_dir)
        .join(file_name);
    let note = (!setup.trusted && project_file.exists()).then(|| {
        format!(
            "{} is ignored because the project is not trusted. Pass -a to trust it.",
            project_file.display()
        )
    });
    let no_servers = format!(
        "No MCP servers configured. Add them to {} or {}.",
        setup.agent_dir.join(file_name).display(),
        Path::new(&setup.app.project_config_dir)
            .join(file_name)
            .display(),
    );
    let cancel = CancellationToken::new();
    let app = Arc::new(setup.app.mcp.clone());
    let caps = Arc::new(setup.settings.get::<McpSettings>().clone());
    let supervisor = Arc::new(SupervisorHandle::start());
    let connect_supervisor = Arc::clone(&supervisor);
    let piece_supervisor = Arc::clone(&supervisor);
    let work = async {
        let rows = connect_all(
            servers,
            setup.cwd.to_path_buf(),
            setup.agent_dir.to_path_buf(),
            Arc::clone(&app),
            Arc::clone(&caps),
            setup.children,
            &connect_supervisor,
            &cancel,
        );
        let pieces = async {
            match owner {
                PieceOwner::Chat => None,
                PieceOwner::Report => {
                    let env = RegistryEnv {
                        root_session_id: ROOT_SESSION_ID,
                        agent_dir: setup.agent_dir,
                        daemon_socket: None,
                        spill_dir: setup.spill_dir,
                        cwd: setup.cwd,
                        supervisor: piece_supervisor,
                        app: setup.app,
                        caps: setup.settings.get::<McpSettings>(),
                        children: setup.children,
                        trusted: setup.trusted,
                        kept_servers: false,
                        // The tab lists what the main agent's grants start, since that is the
                        // session whose panel it draws.
                        kernel_wrap: None, grants: &setup.settings.default_extension_tools,
                    };
                    Some(StartedPieces::start(setup.settings, &env).await)
                }
            }
        };
        tokio::join!(rows, pieces)
    };
    tokio::pin!(work);
    let (mut rows, pieces) = tokio::select! {
        joined = &mut work => joined,
        code = interrupt => {
            cancel.cancel();
            // The connects end first; a piece connect is waited out, up to startupWaitSecs.
            let (_rows, pieces) = work.await;
            drop(pieces);
            supervisor.stop_all().await;
            return Ok(Listing::Interrupted(code));
        }
    };
    rows.sort_by(|a, b| a.entry.name.cmp(&b.entry.name));
    let statuses = supervisor.status().await;
    for row in &mut rows {
        let status = status_of(&statuses, &row.entry);
        row.restarts = status.map_or(0, |status| status.restarts);
        row.pid = status.and_then(|status| match &status.state {
            ChildState::Ready { pid } => Some(*pid),
            _ => None,
        });
        row.resolved = resolved_values(&row.entry.config.transport, &app, &caps).await;
    }

    let failed = !errors.is_empty()
        || rows
            .iter()
            .any(|row| matches!(row.state, ServerState::Failed(_)));
    // The daemon tree is part of `frank mcp list` only; the chat's `/mcp` report leaves it out.
    let daemon = match owner {
        PieceOwner::Report => Some(daemon_tree(
            &process_table().unwrap_or_default(),
            &configured,
        )),
        PieceOwner::Chat => None,
    };
    let mask = Mask::new(setup.settings.get::<SecretsSettings>());
    let text = if json {
        format!(
            "{}\n",
            json_report(
                &rows,
                &errors,
                note.as_deref(),
                &app,
                &mask,
                daemon.as_deref().unwrap_or_default(),
            )
        )
    } else {
        rows_text(
            &rows,
            &errors,
            note.as_deref(),
            &no_servers,
            hook_timeout_ms,
            &app,
            &mask,
            daemon.as_deref(),
        )
    };
    Ok(Listing::Report(Report {
        text,
        failed,
        rows,
        pieces,
        supervisor,
    }))
}

/// The cwd as the shell typed it. `current_dir` resolves symlinks (`/tmp` becomes `/private/tmp`
/// on macOS), so `$PWD` is shown when it names the same directory.
fn shell_cwd(cwd: &Path) -> PathBuf {
    let same_dir =
        |pwd: &Path| matches!((pwd.canonicalize(), cwd.canonicalize()), (Ok(a), Ok(b)) if a == b);
    std::env::var_os("PWD")
        .map(PathBuf::from)
        .filter(|pwd| same_dir(pwd))
        .unwrap_or_else(|| cwd.to_path_buf())
}

/// Connects the enabled servers concurrently. A connected server stays under the supervisor until
/// `run` stops it, so a server that dies comes back on its own. Disabled servers are listed without
/// connecting.
#[allow(clippy::too_many_arguments)]
async fn connect_all(
    servers: Vec<McpServerEntry>,
    cwd: PathBuf,
    agent_dir: PathBuf,
    app: Arc<McpConfig>,
    caps: Arc<McpSettings>,
    children: &ChildrenConfig,
    supervisor: &Arc<SupervisorHandle>,
    cancel: &CancellationToken,
) -> Vec<Row> {
    let mut rows = Vec::with_capacity(servers.len());
    let mut pending = Vec::with_capacity(servers.len());
    for entry in servers {
        if !entry.config.enabled {
            rows.push(Row {
                entry,
                state: ServerState::Disabled,
                tools: Vec::new(),
                restarts: 0,
                pid: None,
                resolved: Vec::new(),
                auth: None,
                client: None,
            });
            continue;
        }
        pending.push((
            entry.clone(),
            tokio::spawn(connect_one(
                entry,
                Arc::clone(&app),
                Arc::clone(&caps),
                *children,
                Arc::clone(supervisor),
                cwd.clone(),
                agent_dir.clone(),
                cancel.clone(),
            )),
        ));
    }
    for (entry, task) in pending {
        let row = match task.await {
            Ok(row) => row,
            Err(error) => {
                let auth = oauth::auth_state(&entry.config, &agent_dir, &entry.name);
                Row {
                    entry,
                    state: ServerState::Failed(join_failure(error)),
                    tools: Vec::new(),
                    restarts: 0,
                    pid: None,
                    resolved: Vec::new(),
                    auth,
                    client: None,
                }
            }
        };
        rows.push(row);
    }
    rows
}

#[allow(clippy::too_many_arguments)]
async fn connect_one(
    entry: McpServerEntry,
    app: Arc<McpConfig>,
    caps: Arc<McpSettings>,
    children: ChildrenConfig,
    supervisor: Arc<SupervisorHandle>,
    cwd: PathBuf,
    agent_dir: PathBuf,
    cancel: CancellationToken,
) -> Row {
    let target = ConnectTarget {
        app: &app,
        caps: &caps,
        children: &children,
        supervisor: &supervisor,
        cwd: &cwd,
        agent_dir: &agent_dir,
        root_session_id: ROOT_SESSION_ID,
        cancel: &cancel,
    };
    let outcome = connect_within(&entry.name, &entry.config, &target).await;
    let auth = oauth::auth_state(&entry.config, &agent_dir, &entry.name);
    match outcome {
        Ok(client) => {
            let tools: Vec<String> = client
                .tools()
                .iter()
                .map(|tool| tool.name.clone())
                .collect();
            Row {
                entry,
                state: ServerState::Connected,
                tools,
                restarts: 0,
                pid: None,
                resolved: Vec::new(),
                auth,
                client: Some(client),
            }
        }
        Err(error) => Row {
            entry,
            state: ServerState::Failed(error),
            tools: Vec::new(),
            restarts: 0,
            pid: None,
            resolved: Vec::new(),
            auth,
            client: None,
        },
    }
}

/// The supervisor's status for the named server, if it has one. A row with a `frank` object runs
/// as an extension child and every other row as an MCP child.
fn status_of<'a>(statuses: &'a [ChildStatus], entry: &McpServerEntry) -> Option<&'a ChildStatus> {
    let name = entry.name.as_str();
    let is_frank = entry.config.frank.is_some();
    statuses.iter().find(|status| match &status.key {
        ChildKey::Ext(key) => is_frank && &**key == name,
        ChildKey::Mcp(key) => !is_frank && &**key == name,
        _ => false,
    })
}

/// One MCP-like process under a `frank-daemon`: its RSS, its owner phrase and its parent.
struct DaemonProc {
    pid: u32,
    rss_kib: u64,
    owner: String,
    parent_pid: u32,
    parent_argv0: String,
}

/// One row of the process table: `pid`, `ppid`, resident KiB and the argument tokens.
struct Proc<'a> {
    pid: u32,
    ppid: u32,
    rss_kib: u64,
    args: Vec<&'a str>,
}

/// `ps -A -o pid=,ppid=,rss=,args=`, read the way doctor's `process_table` reads its table. `None`
/// when ps fails.
fn process_table() -> Option<String> {
    let output = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,rss=,args="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn argv0<'a>(args: &[&'a str]) -> &'a str {
    args.first()
        .and_then(|arg| arg.rsplit('/').next())
        .unwrap_or("")
}

/// Whether a process IS an MCP server by what it runs: its argv0 file name contains `mcp`, or, for
/// a runtime or package runner, a path part of the script or package it runs does. Inline code
/// (`-c`, `-e`, `-p`) runs no file, so its text never counts.
fn is_mcp_program(args: &[&str]) -> bool {
    const RUNNERS: [&str; 8] = [
        "node", "nodejs", "python", "bun", "bunx", "deno", "npx", "uvx",
    ];
    const INLINE: [&str; 5] = ["-c", "-e", "-p", "--eval", "--print"];
    // Flags whose value is the next argument, not the script.
    const VALUE_FLAGS: [&str; 5] = [
        "-r",
        "--require",
        "--import",
        "--loader",
        "--experimental-loader",
    ];
    let name = argv0(args);
    // A versioned interpreter (`python3.12`, `node18`) runs as its base name.
    let runner = name.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    if !RUNNERS.contains(&runner) {
        return name.to_lowercase().contains("mcp");
    }
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        if INLINE.contains(arg) {
            return false;
        }
        if VALUE_FLAGS.contains(arg) {
            rest.next();
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        // `deno run SCRIPT` and `bun run SCRIPT` name the script after the subcommand.
        if *arg == "run" && matches!(runner, "deno" | "bun") {
            continue;
        }
        return arg
            .split('/')
            .any(|part| part.to_lowercase().contains("mcp"));
    }
    false
}

/// Every MCP process that descends from a `frank-daemon` in `table`: one a configured stdio row
/// owns, or one `is_mcp_program` says is an MCP server. Its owner is the configured servers that
/// command runs, with the first one's config source, else none. `frank-daemon` itself is never
/// listed.
fn daemon_tree(table: &str, configured: &[McpServerEntry]) -> Vec<DaemonProc> {
    let procs: Vec<Proc> = table
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some(Proc {
                pid: fields.next()?.parse().ok()?,
                ppid: fields.next()?.parse().ok()?,
                rss_kib: fields.next()?.parse().ok()?,
                args: fields.collect(),
            })
        })
        .collect();
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|proc| (proc.pid, proc)).collect();
    let under_daemon = |proc: &Proc| {
        let mut seen = HashSet::new();
        let mut ppid = proc.ppid;
        while let Some(parent) = by_pid.get(&ppid) {
            if !seen.insert(ppid) {
                break;
            }
            if argv0(&parent.args) == "frank-daemon" {
                return true;
            }
            ppid = parent.ppid;
        }
        false
    };
    // A configured stdio row owns a process only when that process is running that command
    // with every configured argument. An argv0 such as `npx` or `node` is not enough.
    let owned_by = |proc: &Proc| -> Vec<&McpServerEntry> {
        configured
            .iter()
            .filter(|entry| match &entry.config.transport {
                McpTransport::Stdio { command, args, .. } => {
                    let file = command.rsplit('/').next().unwrap_or(command);
                    let line = proc.args.join(" ");
                    argv0(&proc.args) == file
                        && args.iter().all(|want| {
                            proc.args.iter().any(|arg| *arg == want) || line.contains(want.as_str())
                        })
                }
                McpTransport::Http { .. } => false,
            })
            .collect()
    };
    procs
        .iter()
        .filter(|proc| argv0(&proc.args) != "frank-daemon")
        .filter(|proc| under_daemon(proc))
        .filter(|proc| !owned_by(proc).is_empty() || is_mcp_program(&proc.args))
        .map(|proc| {
            let mut servers = owned_by(proc);
            let longest = servers
                .iter()
                .filter_map(|entry| match &entry.config.transport {
                    McpTransport::Stdio { args, .. } => Some(args.len()),
                    McpTransport::Http { .. } => None,
                })
                .max();
            if let Some(longest) = longest {
                servers.retain(|entry| match &entry.config.transport {
                    McpTransport::Stdio { args, .. } => args.len() == longest,
                    McpTransport::Http { .. } => false,
                });
            }
            let owner = match servers.first() {
                None => "none (no config row)".to_owned(),
                Some(first) => format!(
                    "server {} config {}",
                    servers
                        .iter()
                        .map(|entry| entry.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    first.source.display()
                ),
            };
            DaemonProc {
                pid: proc.pid,
                rss_kib: proc.rss_kib,
                owner,
                parent_pid: proc.ppid,
                parent_argv0: by_pid
                    .get(&proc.ppid)
                    .map_or("unknown", |parent| argv0(&parent.args))
                    .to_owned(),
            }
        })
        .collect()
}

/// The `daemon tree:` lines: one per MCP-like process, or the no-process line when there are none.
fn daemon_text(out: &mut String, daemon: &[DaemonProc]) {
    if daemon.is_empty() {
        out.push_str("daemon tree: no MCP process\n");
    }
    for proc in daemon {
        out.push_str(&format!(
            "daemon tree: pid {} rss {}KiB owner: {} parent {} {}\n",
            proc.pid, proc.rss_kib, proc.owner, proc.parent_pid, proc.parent_argv0
        ));
    }
}

fn daemon_json(daemon: &[DaemonProc]) -> Value {
    Value::Array(
        daemon
            .iter()
            .map(|proc| {
                object(vec![
                    ("pid", json!(proc.pid)),
                    ("rssKib", json!(proc.rss_kib)),
                    ("owner", json!(proc.owner)),
                    ("parentPid", json!(proc.parent_pid)),
                    ("parentArgv0", json!(proc.parent_argv0)),
                ])
            })
            .collect(),
    )
}

/// The text report: a line for each config error and each server, then the note, then the daemon
/// tree when the report carries one.
#[allow(clippy::too_many_arguments)]
fn rows_text(
    rows: &[Row],
    errors: &[String],
    note: Option<&str>,
    no_servers: &str,
    hook_timeout_ms: u64,
    app: &McpConfig,
    mask: &Mask,
    daemon: Option<&[DaemonProc]>,
) -> String {
    let mut out = String::new();
    if rows.is_empty() && errors.is_empty() {
        out.push_str(&format!("{no_servers}\n"));
    }
    for error in errors {
        out.push_str(&format!("config error: {error}\n"));
    }
    for row in rows {
        write_row(&mut out, row, hook_timeout_ms, app, mask);
    }
    if let Some(note) = note {
        out.push_str(&format!("{note}\n"));
    }
    if let Some(daemon) = daemon {
        daemon_text(&mut out, daemon);
    }
    out
}

fn write_row(out: &mut String, row: &Row, hook_timeout_ms: u64, app: &McpConfig, mask: &Mask) {
    let entry = &row.entry;
    let shown = mask.transport(&entry.config.transport, &row.resolved);
    let state = match &row.state {
        ServerState::Connected => format!("connected, {}", tool_count(row.tools.len())),
        state => state.label().to_owned(),
    };
    out.push_str(&format!(
        "{}: {state} ({}, {})\n",
        entry.name,
        entry.config.exposure.as_str(),
        entry.scope.as_str()
    ));
    out.push_str(&format!("  {}\n", shown.line));
    if let Some(path) = &entry.override_source {
        out.push_str(&format!("  project override: {}\n", path.display()));
    }
    if row.restarts > 0 {
        out.push_str(&format!("  restarts {}\n", row.restarts));
    }
    if let Some(pid) = row.pid {
        out.push_str(&format!("  pid {pid}\n"));
    }
    if entry.config.timeout_secs.is_some() {
        let timeout = effective_timeout(&entry.config, app);
        out.push_str(&format!("  timeout {}\n", timeout_text(timeout)));
    }
    if let Some(auth) = &row.auth {
        out.push_str(&format!("  auth: {}\n", auth_text(auth, &entry.name)));
    }
    if !row.tools.is_empty() {
        out.push_str(&format!("  tools: {}\n", tools_text(entry, &row.tools)));
    }
    if let Some(frank) = &entry.config.frank {
        out.push_str(&format!(
            "  frank: tools {} named, hostTools {}, hookTimeoutMs {}\n",
            frank.tools.len(),
            frank.host_tools,
            frank.hook_timeout_ms.unwrap_or(hook_timeout_ms)
        ));
        if frank.scope == ExtScope::Host {
            out.push_str(
                "  frank.scope \"host\" runs one instance per session until U-generation\n",
            );
        }
        if let Some(client) = &row.client {
            for (_, message) in client.diagnostics() {
                let message = shown.scrub(&message);
                out.push_str(&format!("  {}\n", message.replace('\n', "\n  ")));
            }
        }
    }
    if let ServerState::Failed(error) = &row.state {
        out.push_str(&format!("  {}\n", shown.scrub(error).replace('\n', "\n  ")));
    }
}

/// The `auth:` line of one row: what the stored grant says, or that the server has none yet.
fn auth_text(auth: &AuthState, server: &str) -> String {
    match auth {
        AuthState::SignedIn {
            expires_in_secs: Some(secs),
            fresh: true,
        } => format!("oauth, signed in, expires in {}", expires_text(*secs)),
        AuthState::SignedIn { fresh: true, .. } => "oauth, signed in".to_owned(),
        AuthState::SignedIn { fresh: false, .. } => {
            "oauth, signed in, refreshes on the next request".to_owned()
        }
        AuthState::NotSignedIn => {
            format!("oauth, not signed in; run frank mcp login {server}")
        }
    }
}

/// A remaining lifetime: whole minutes from two minutes up, else seconds.
fn expires_text(secs: u64) -> String {
    if secs >= 120 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

fn tool_count(count: usize) -> String {
    let noun = if count == 1 { "tool" } else { "tools" };
    format!("{count} {noun}")
}

/// The timeout line's text: `off`, whole seconds, or milliseconds.
fn timeout_text(timeout: Option<Duration>) -> String {
    match timeout {
        None => "off".to_owned(),
        Some(timeout) if timeout.subsec_nanos() == 0 => format!("{}s", timeout.as_secs()),
        Some(timeout) => format!("{}ms", timeout.as_millis().max(1)),
    }
}

/// A transport as any command may show it: `command arg...` or the URL.
pub fn shown_transport(transport: &McpTransport, secrets: &SecretsSettings) -> String {
    Mask::new(secrets).transport(transport, &[]).line
}

fn tools_text(entry: &McpServerEntry, tools: &[String]) -> String {
    tools
        .iter()
        .map(|name| {
            let shown = match &entry.config.frank {
                None => name.clone(),
                Some(frank) => frank
                    .tools
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| format!("{name} unnamed")),
            };
            if matches!(entry.config.exposure_of(name), McpExposure::Hidden) {
                format!("{shown} [hidden]")
            } else {
                shown
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Indent-2 JSON in pi's shape: each server's fields in pi's order, and empty arrays on one line.
fn json_report(
    rows: &[Row],
    errors: &[String],
    note: Option<&str>,
    app: &McpConfig,
    mask: &Mask,
    daemon: &[DaemonProc],
) -> String {
    let mut fields = vec![
        (
            "servers",
            Value::Array(rows.iter().map(|row| json_server(row, app, mask)).collect()),
        ),
        ("errors", json!(errors)),
    ];
    if let Some(note) = note {
        fields.push(("note", json!(note)));
    }
    fields.push(("daemonTree", daemon_json(daemon)));
    serde_json::to_string_pretty(&object(fields))
        .expect("a report of strings and numbers serializes")
}

fn json_server(row: &Row, app: &McpConfig, mask: &Mask) -> Value {
    let entry = &row.entry;
    let shown = mask.transport(&entry.config.transport, &row.resolved);
    let exposure = entry.config.exposure.as_str();
    let mut fields = vec![
        ("name", json!(entry.name)),
        ("scope", json!(entry.scope.as_str())),
        ("source", json!(entry.source.display().to_string())),
    ];
    if let Some(path) = &entry.override_source {
        fields.push(("override", json!(path.display().to_string())));
    }
    fields.extend([
        ("enabled", json!(entry.config.enabled)),
        ("exposure", json!(exposure)),
        ("transport", json!(shown.line)),
        ("state", json!(row.state.label())),
        ("restarts", json!(row.restarts)),
        ("tools", json!(row.tools)),
    ]);
    if let Some(pid) = row.pid {
        fields.push(("pid", json!(pid)));
    }
    if entry.config.timeout_secs.is_some() {
        let timeout_ms = effective_timeout(&entry.config, app).map_or(0, |timeout| {
            u64::try_from(timeout.as_millis().max(1)).unwrap_or(u64::MAX)
        });
        fields.push(("timeoutMs", json!(timeout_ms)));
    }
    if let Some(auth) = &row.auth {
        let mut oauth = vec![(
            "signedIn",
            json!(matches!(auth, AuthState::SignedIn { .. })),
        )];
        if let AuthState::SignedIn {
            expires_in_secs: Some(secs),
            ..
        } = auth
        {
            oauth.push(("expiresInSecs", json!(secs)));
        }
        fields.push(("oauth", object(oauth)));
    }
    // Only tools whose effective exposure differs from the server's, as pi reports them.
    let overrides: Vec<(&str, Value)> = row
        .tools
        .iter()
        .filter_map(|name| {
            let effective = entry.config.exposure_of(name).as_str();
            (effective != exposure).then(|| (name.as_str(), json!(effective)))
        })
        .collect();
    if !overrides.is_empty() {
        fields.push(("toolExposure", object(overrides)));
    }
    if let ServerState::Failed(error) = &row.state {
        fields.push(("error", json!(shown.scrub(error))));
    }
    object(fields)
}

/// A JSON object whose keys keep the order given here.
fn object(fields: Vec<(&str, Value)>) -> Value {
    Value::Object(
        fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}
