//! The side panel's settings: the `[panel]`, `[daemon]`, `[rpc]`, `[chat]` and `[kb]` tables of `settings.toml`
//! in the agent directory, plus the theme keys the page is coloured by. Every other table is ignored, and a
//! missing file means every default.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use serde::Deserialize;

// The built-in values of the keys below; the registry rows in `frank-settings` state the same.
const SAMPLE_MS: u64 = 1000;
const READ_TIMEOUT_SECS: u64 = 5;
const WRITE_TIMEOUT_SECS: u64 = 2;
const HEAD_LIMIT_BYTES: u64 = 8192;
const MAX_CONNECTIONS: usize = 64;
const RETRY_MS: u64 = 250;
const IDLE_EXIT_SECS: u64 = 300;
const ABANDONED_POLL_MS: u64 = 1000;
const ACCEPT_BACKOFF_MS: u64 = 1000;
const WAKE_TIMEOUT_MS: u64 = 1000;
const UNDO_SECS: u64 = 6;
const SIGN_IN_MINUTES: u64 = 10;
const BODY_LIMIT_BYTES: usize = 65536;
const CONTRIBUTIONS_REFRESH_SECS: u64 = 600;
const CONTRIBUTIONS_VISIBLE_SECS: u64 = 90;
const CONTRIBUTIONS_REQUESTS_PER_HOUR: u64 = 40;
const LOG_MAX_BYTES: u64 = 2_000_000;
const DEFAULT_RECORD_MAX_BYTES: usize = 67_108_864;
const EXIT_SENDER_ARGV_MAX_CHARS: usize = 200;

/// The `[panel]` table: the HTTP server and the feed the panel serves.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PanelSettings {
    /// The IP:port the panel binds; a wildcard address is refused. Key `panel.listen`, default `127.0.0.1:7717`.
    pub listen: String,
    /// Milliseconds between keep-alive frames on an idle `/panel/events` stream. Key `panel.sampleMs`, default 1000.
    pub sample_ms: u64,
    /// Most snapshots the panel keeps for its history graph. Key `panel.historyPoints`, default 60.
    pub history_points: usize,
    /// Seconds a panel client has to send its whole request head before its connection is dropped. Key `panel.readTimeoutSecs`, default 5.
    pub read_timeout_secs: u64,
    /// Seconds a panel write may stall before its connection is dropped. Key `panel.writeTimeoutSecs`, default 2.
    pub write_timeout_secs: u64,
    /// Most bytes of a request head the panel reads. Key `panel.headLimitBytes`, default 8192.
    pub head_limit_bytes: u64,
    /// Most panel connections served at once; one more is closed without an answer. Key `panel.maxConnections`, default 64.
    pub max_connections: usize,
    /// The wait before the next subscribe attempt while no daemon answers, in milliseconds. Key `panel.retryMs`, default 250.
    pub retry_ms: u64,
    /// Seconds with no daemon feed and no HTTP client before the panel exits. Key `panel.idleExitSecs`, default 300.
    pub idle_exit_secs: u64,
    /// Milliseconds between checks of whether the panel still has a reason to run. Key `panel.abandonedPollMs`, default 1000.
    pub abandoned_poll_ms: u64,
    /// The pause after a failed accept, in milliseconds. Key `panel.acceptBackoffMs`, default 1000.
    pub accept_backoff_ms: u64,
    /// Milliseconds the closing server waits to wake its accept thread. Key `panel.wakeTimeoutMs`, default 1000.
    pub wake_timeout_ms: u64,
    /// Widest the docked side-panel column grows, in cells. Key `panel.dockCols`, default 60.
    pub dock_cols: usize,
    /// Maximum width of the minimised panel, in cells. Key `panel.hudCols`, default 50.
    pub hud_cols: usize,
    /// Host names a request's Host header may carry besides the bound address and, on a loopback bind, the loopback names. Key `panel.allowedHosts`, default empty.
    pub allowed_hosts: Vec<String>,
    /// Whether the portal page is open to your own Tailscale devices, after signing in once. Key `panel.phone`, default false.
    pub phone: bool,
    /// Seconds an answer can be undone before it is sent. Key `panel.undoSecs`, default 6.
    pub undo_secs: u64,
    /// Minutes a sign-in code works. Key `panel.signInMinutes`, default 10.
    pub sign_in_minutes: u64,
    /// The notes files the Plan tab reads. Key `panel.planFiles`, default `Finish plan.md` and `Checklists.md`.
    pub plan_files: Vec<String>,
    /// Most bytes of one message the portal page may send in one go. Key `panel.bodyLimitBytes`, default 65536.
    pub body_limit_bytes: usize,
    /// Each project's notes folder, as `<project folder>=<notes folder>` rows, with an optional `=<name>` after them.
    /// Rows that share a notes folder are one project. Key `panel.notes`, default empty.
    /// A folder alone hides a project. Discovered notes need no row.
    pub notes: Vec<String>,
    /// Seconds between GitHub refreshes. Key `panel.contributionsRefreshSecs`, default 600.
    pub contributions_refresh_secs: u64,
    /// Seconds a read keeps Contributions visible. Key `panel.contributionsVisibleSecs`, default 90.
    pub contributions_visible_secs: u64,
    /// Most GitHub requests in a rolling hour; at least 10 so one full refresh fits. Key `panel.contributionsRequestsPerHour`, default 40.
    pub contributions_requests_per_hour: u64,
    /// Additional parents of project folders. Key `panel.projectsFolders`, default empty.
    pub projects_folders: Vec<String>,
}

/// One `panel.notes` row, parsed by the shared rule in `frank_panel_wire::project`.
pub use crate::tabs::project::NoteRow as NotesRow;

impl PanelSettings {
    /// Every `panel.notes` row, in the order given.
    pub fn note_rows(&self) -> Vec<NotesRow> {
        crate::tabs::project::parse_note_rows(&self.notes)
    }

    /// The first existing notes directory specified for `project`, else its discovered notes directory.
    pub fn notes_folder(&self, project: &Path) -> Option<PathBuf> {
        self.note_rows()
            .into_iter()
            .filter(|row| row.folder == project)
            .find_map(|row| row.notes.filter(|notes| notes.is_dir()))
            .or_else(|| crate::tabs::project::notes_dir_of(project, &self.plan_files))
    }

    /// Projects hidden by folder-only `panel.notes` rows.
    pub fn hidden_folders(&self) -> Vec<PathBuf> {
        crate::tabs::project::hidden_folders(&self.note_rows())
    }
}

impl Default for PanelSettings {
    fn default() -> Self {
        Self {
            listen: std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 7717)).to_string(),
            sample_ms: SAMPLE_MS,
            history_points: 60,
            read_timeout_secs: READ_TIMEOUT_SECS,
            write_timeout_secs: WRITE_TIMEOUT_SECS,
            head_limit_bytes: HEAD_LIMIT_BYTES,
            max_connections: MAX_CONNECTIONS,
            retry_ms: RETRY_MS,
            idle_exit_secs: IDLE_EXIT_SECS,
            abandoned_poll_ms: ABANDONED_POLL_MS,
            accept_backoff_ms: ACCEPT_BACKOFF_MS,
            wake_timeout_ms: WAKE_TIMEOUT_MS,
            dock_cols: 60,
            hud_cols: 50,
            allowed_hosts: Vec::new(),
            phone: false,
            undo_secs: UNDO_SECS,
            sign_in_minutes: SIGN_IN_MINUTES,
            plan_files: vec!["Finish plan.md".to_string(), "Checklists.md".to_string()],
            body_limit_bytes: BODY_LIMIT_BYTES,
            notes: Vec::new(),
            contributions_refresh_secs: CONTRIBUTIONS_REFRESH_SECS,
            contributions_visible_secs: CONTRIBUTIONS_VISIBLE_SECS,
            contributions_requests_per_hour: CONTRIBUTIONS_REQUESTS_PER_HOUR,
            projects_folders: Vec::new(),
        }
    }
}

/// The `[daemon]` table: where the daemon's files live and the panel's log.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DaemonSettings {
    /// The daemon's directory; empty means `daemon/` under the agent directory. Key `daemon.dir`, default `""`.
    pub dir: String,
    /// Size in bytes at which a process log is cut. Key `daemon.logMaxBytes`, default 2000000.
    pub log_max_bytes: u64,
    /// The panel's log file name, inside the daemon directory. Key `daemon.panelLogFile`, default `panel.log`.
    pub panel_log_file: String,
}

impl Default for DaemonSettings {
    fn default() -> Self {
        Self {
            dir: String::new(),
            log_max_bytes: LOG_MAX_BYTES,
            panel_log_file: "panel.log".to_string(),
        }
    }
}

/// The `[rpc]` table: the daemon wire's framing, which this program's subscribe connection uses.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RpcSettings {
    /// Most bytes one daemon-wire record may hold, its newline included. Key `rpc.recordMaxBytes`, default 67108864.
    pub record_max_bytes: usize,
}

impl Default for RpcSettings {
    fn default() -> Self {
        Self {
            record_max_bytes: DEFAULT_RECORD_MAX_BYTES,
        }
    }
}

/// The `[kb]` table: the knowledge base folder. The `kb` owns it; this program reads `dir` only.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct KbSettings {
    /// The knowledge base folder, `~/` expanded by [`KbSettings::folder`]. Key `kb.dir`, default empty.
    pub dir: String,
}

impl KbSettings {
    /// The knowledge base folder `kb.dir` names, `~/` expanded; `None` when it is empty.
    pub fn folder(&self) -> Option<PathBuf> {
        let dir = self.dir.trim();
        if dir.is_empty() {
            None
        } else {
            expand_home(dir)
        }
    }
}

/// The `[lanes]` table: where lane worktrees are made. The lanes own it; this program reads `workspaceDir` only.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LanesSettings {
    /// The folder lane worktrees are made in, relative to the agent folder unless absolute; empty means `lanes` under it. Key `lanes.workspaceDir`, default empty.
    pub workspace_dir: String,
}

/// The `[chat]` table, read for the keys the exit line, the page theme and the page's new-tab command need. The chat owns them.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChatSettings {
    /// The argv a new chat tab runs; empty means the default command. Key `chat.newTabCommand`, default empty.
    pub new_tab_command: Vec<String>,
    /// Characters of the sending process's command line an exit reason names; 0 names the pid only. Key `chat.exitSenderArgvMaxChars`, default 200.
    pub exit_sender_argv_max_chars: usize,
    /// The theme `theme = "auto"` draws on a light background. Key `chat.lightTheme`, default `light`.
    pub light_theme: String,
    /// The theme `theme = "auto"` draws on a dark background. Key `chat.darkTheme`, default `default`.
    pub dark_theme: String,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            new_tab_command: Vec::new(),
            exit_sender_argv_max_chars: EXIT_SENDER_ARGV_MAX_CHARS,
            light_theme: "light".to_string(),
            dark_theme: "default".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    pub panel: PanelSettings,
    pub daemon: DaemonSettings,
    pub rpc: RpcSettings,
    pub chat: ChatSettings,
    pub kb: KbSettings,
    pub lanes: LanesSettings,
    /// The `theme` key. `None` is its default, `auto`.
    pub theme: Option<String>,
}

/// The `settings.toml` shape this program reads: the tables and keys it needs, and nothing else.
#[derive(Default, Deserialize)]
#[serde(default)]
struct File {
    panel: PanelSettings,
    daemon: DaemonSettings,
    rpc: RpcSettings,
    chat: ChatSettings,
    kb: KbSettings,
    lanes: LanesSettings,
    theme: Option<String>,
}

/// The agent directory: `FRANK_CODING_AGENT_DIR` when set, else `$HOME/.frank/agent`. A set but
/// empty variable, or no override with no home directory, is an error: a fallback would read and
/// write a directory the user did not name.
pub fn agent_dir() -> Result<PathBuf> {
    match std::env::var_os("FRANK_CODING_AGENT_DIR") {
        Some(dir) if dir.is_empty() => {
            anyhow::bail!("FRANK_CODING_AGENT_DIR is set but empty; unset it to use the default")
        }
        Some(dir) => Ok(PathBuf::from(dir)),
        None => match std::env::var_os("HOME").filter(|home| !home.is_empty()) {
            Some(home) => Ok(PathBuf::from(home).join(".frank").join("agent")),
            None => anyhow::bail!(
                "no agent directory: FRANK_CODING_AGENT_DIR is not set and the home directory is unknown"
            ),
        },
    }
}

/// Read `settings.toml` in `agent_dir`. A missing file is all defaults; a file that is not TOML is
/// an error that names its path.
pub fn load(agent_dir: &Path) -> Result<Settings> {
    let path = agent_dir.join("settings.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Settings::default());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", path.display()));
        }
    };
    let file: File =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    check_ranges(&file)?;
    Ok(Settings {
        panel: file.panel,
        daemon: file.daemon,
        rpc: file.rpc,
        chat: file.chat,
        kb: file.kb,
        lanes: file.lanes,
        theme: file.theme,
    })
}

/// `path` with a leading `~/` expanded to the home directory; `None` when it needs `HOME` and HOME is unset.
fn expand_home(path: &str) -> Option<PathBuf> {
    match path.strip_prefix("~/") {
        Some(rest) => Some(PathBuf::from(std::env::var_os("HOME")?).join(rest)),
        None => Some(PathBuf::from(path)),
    }
}

/// Refuse a value that would make the server or the wire fail silently. A zero timeout or frame
/// cap drops every connection without an answer, so each one must be at least 1.
fn check_ranges(file: &File) -> Result<()> {
    let floors = [
        ("panel.sampleMs", file.panel.sample_ms),
        ("panel.readTimeoutSecs", file.panel.read_timeout_secs),
        ("panel.writeTimeoutSecs", file.panel.write_timeout_secs),
        ("panel.headLimitBytes", file.panel.head_limit_bytes),
        ("panel.maxConnections", file.panel.max_connections as u64),
        ("panel.retryMs", file.panel.retry_ms),
        ("panel.idleExitSecs", file.panel.idle_exit_secs),
        ("panel.abandonedPollMs", file.panel.abandoned_poll_ms),
        ("panel.acceptBackoffMs", file.panel.accept_backoff_ms),
        ("panel.wakeTimeoutMs", file.panel.wake_timeout_ms),
        ("panel.undoSecs", file.panel.undo_secs),
        ("panel.signInMinutes", file.panel.sign_in_minutes),
        ("panel.bodyLimitBytes", file.panel.body_limit_bytes as u64),
        ("rpc.recordMaxBytes", file.rpc.record_max_bytes as u64),
    ];
    for (key, value) in floors {
        if value == 0 {
            anyhow::bail!("{key} must be at least 1");
        }
    }
    anyhow::ensure!(
        (60..=86400).contains(&file.panel.contributions_refresh_secs),
        "panel.contributionsRefreshSecs must be between 60 and 86400"
    );
    anyhow::ensure!(
        (5..=3600).contains(&file.panel.contributions_visible_secs),
        "panel.contributionsVisibleSecs must be between 5 and 3600"
    );
    anyhow::ensure!(
        (10..=40).contains(&file.panel.contributions_requests_per_hour),
        "panel.contributionsRequestsPerHour must be between 10 and 40"
    );
    Ok(())
}

static RECORD_MAX_BYTES: OnceLock<usize> = OnceLock::new();

/// Publish the loaded `rpc.recordMaxBytes` to the daemon wire, which refuses to frame a connection
/// before a reader is installed. Call it once after [`load`], before any daemon connection; the first
/// call wins.
pub fn install_settings(settings: &Settings) {
    let _ = RECORD_MAX_BYTES.set(settings.rpc.record_max_bytes);
    frank_rpc::transport::install_record_cap(record_max_bytes);
}

fn record_max_bytes() -> usize {
    *RECORD_MAX_BYTES.get_or_init(|| RpcSettings::default().record_max_bytes)
}
