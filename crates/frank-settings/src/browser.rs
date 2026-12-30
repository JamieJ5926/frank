use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserSettings {
    pub enabled: bool,
    /// Hosts `browser_read` may reach. Empty means any public host.
    pub allow_hosts: Vec<String>,
    /// Bytes of page text one `browser_read` call returns when it names no `max_bytes`.
    pub max_bytes: usize,
    pub max_bytes_ceiling: usize,
    /// Whether the native `browser_session` tool is offered.
    pub session_enabled: bool,
    /// How many CDP frames the browser's socket reader may hold queued for its actor.
    pub cdp_queue_depth: usize,
    /// Most bytes one CDP frame from the browser's socket may carry, and most bytes the reader may hold queued for its actor at once.
    pub cdp_frame_max_bytes: usize,
    /// Chrome or Chromium binary `browser_session` launches. Unset: probe the known locations.
    pub chrome_path: Option<String>,
    /// Seconds a launched Chrome may take to write its DevTools port file.
    pub launch_timeout_secs: u64,
    /// Seconds the `/json/version` request to a launched Chrome may take.
    pub version_timeout_secs: u64,
    /// Seconds one CDP call may wait for its reply.
    pub call_timeout_secs: u64,
    /// Seconds the CDP websocket handshake and startup calls may take.
    pub startup_timeout_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "browser.enabled",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the bundled browser piece starts. It runs on `extensions.bun` and serves `browser_read`. A missing `extensions.bun` prints nothing at start and disables only this piece; a `browser_read` call then answers that bun is not installed.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.allowHosts",
        category: Category::Tools,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Hosts `browser_read` may reach. Empty means any public host. Loopback, link-local, private and cloud-metadata addresses are refused. A non-empty list allows exactly the hosts it names, loopback and private included, compared by host name without port, ignoring case. It refuses every other host, redirect hops included.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "browser.maxBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "16384",
        doc: "Bytes of page text one `browser_read` returns when the call names no `max_bytes`. Longer text is cut and the result says so. A value above `browser.maxBytesCeiling` counts as the ceiling, and a value below 1 stops the piece from starting.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.maxBytesCeiling",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "131072",
        doc: "Most bytes of page text a `browser_read` call may ask for with `max_bytes`. A value below 1 stops the piece from starting. A result longer than `[mcp] outputMaxBytes` is cut again by the host.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.cdpQueueDepth",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "64",
        doc: "How many CDP frames the browser's socket reader may hold queued for its actor. The reader waits once the queue is full.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.cdpFrameMaxBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "16777216",
        doc: "Most bytes one CDP frame from the browser's socket may carry, and most bytes the reader may hold queued for its actor at once. A frame over this fails the browser call with `browser.cdpFrameMaxBytes` named. The reader waits when a frame would take the queue past it.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.sessionEnabled",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the native `browser_session` tool is offered when a run names it with `--tools`. `false` drops it. It is independent of `browser.enabled`, which starts the bundled piece that serves `browser_read`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.chromePath",
        category: Category::Tools,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Chrome or Chromium binary `browser_session` launches. Unset means it probes the known Chrome and Chromium locations at each launch. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "browser.launchTimeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds a launched Chrome may take to write its DevTools port file before `browser_session` open fails with a timeout.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.versionTimeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds the `/json/version` request to a launched Chrome may take before `browser_session` open fails with a timeout.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.callTimeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "15",
        doc: "Seconds one CDP call from `browser_session` may wait for its reply, and the bound on a navigation's load wait.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "browser.startupTimeoutSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds the CDP websocket handshake and the startup calls of a new page may take before the open fails.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "browser.enabled" => settings.get::<BrowserSettings>().enabled.to_string(),
        "browser.allowHosts" => settings.get::<BrowserSettings>().allow_hosts.join(","),
        "browser.maxBytes" => settings.get::<BrowserSettings>().max_bytes.to_string(),
        "browser.maxBytesCeiling" => settings
            .get::<BrowserSettings>()
            .max_bytes_ceiling
            .to_string(),
        "browser.cdpQueueDepth" => settings
            .get::<BrowserSettings>()
            .cdp_queue_depth
            .to_string(),
        "browser.cdpFrameMaxBytes" => settings
            .get::<BrowserSettings>()
            .cdp_frame_max_bytes
            .to_string(),
        "browser.sessionEnabled" => settings
            .get::<BrowserSettings>()
            .session_enabled
            .to_string(),
        "browser.launchTimeoutSecs" => settings
            .get::<BrowserSettings>()
            .launch_timeout_secs
            .to_string(),
        "browser.versionTimeoutSecs" => settings
            .get::<BrowserSettings>()
            .version_timeout_secs
            .to_string(),
        "browser.callTimeoutSecs" => settings
            .get::<BrowserSettings>()
            .call_timeout_secs
            .to_string(),
        "browser.startupTimeoutSecs" => settings
            .get::<BrowserSettings>()
            .startup_timeout_secs
            .to_string(),
        "browser.chromePath" => text_or_unset(&settings.get::<BrowserSettings>().chrome_path),
        _ => return None,
    })
}

impl Group for BrowserSettings {
    type Doc = Settings;
    const KEY: &'static str = "browser";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The browser piece. A maxBytes or maxBytesCeiling below 1 is not clamped here: the piece exits 2 and does not start.
enabled = true
allowHosts = []
maxBytes = 16384
maxBytesCeiling = 131072
cdpQueueDepth = 64
cdpFrameMaxBytes = 16777216
sessionEnabled = true
launchTimeoutSecs = 30
versionTimeoutSecs = 30
callTimeoutSecs = 15
startupTimeoutSecs = 30
"#;
}
