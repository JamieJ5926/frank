use super::*;

/// The `[mcp]` table of the settings layers: the response and discovery-output caps of MCP servers.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpSettings {
    /// Most bytes of one MCP server's HTTP JSON response body.
    #[serde(rename = "responseMaxBytes")]
    pub max_body_bytes: usize,
    /// Most bytes of stdout one MCP server discovery command may print.
    pub command_output_max_bytes: usize,
    /// Most bytes of one stdout line a stdio MCP server may write, newline included.
    pub stdio_line_max_bytes: usize,
    /// Seconds an OAuth refresh request may run before it is cut off, while it holds the grant's lock.
    pub oauth_refresh_timeout_secs: u64,
    /// Seconds an OAuth refresh waits for another process to release the grant's lock.
    pub oauth_lock_wait_secs: u64,
    /// Most `tools/list` pages one MCP server may return before the listing fails.
    pub max_list_pages: usize,
    /// Most outgoing messages queued for one MCP stdio server's stdin. A value of 0 counts as 1.
    pub write_queue_depth: usize,
    /// Most error-level log lines kept per MCP server for `frank mcp list`.
    pub diagnostic_lines: usize,
    /// Most `notifications/message` texts kept per MCP server until they are taken. The oldest go first.
    pub message_limit: usize,
    /// Seconds a stdio MCP server may run with no call before its process is stopped. 0 never stops it.
    pub idle_stop_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "mcp.responseMaxBytes",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "52428800",
        doc: "Most bytes of one MCP server's HTTP JSON response body. A larger body is a transport error naming this key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "mcp.commandOutputMaxBytes",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "52428800",
        doc: "Most bytes of stdout one MCP server discovery command may print. More is an error naming this key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "mcp.stdioLineMaxBytes",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "52428800",
        doc: "Most bytes of one stdout line a stdio MCP server may write, newline included. A longer line stops that server and fails its pending requests with an error naming this key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "mcp.oauthRefreshTimeoutSecs",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "15",
        doc: "Seconds an OAuth refresh request for an MCP server may run before it is cut off. The refresh holds the grant's lock while it runs, so keep it well under `mcp.oauthLockWaitSecs`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "mcp.oauthLockWaitSecs",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds an OAuth refresh for an MCP server waits for another process to release the grant's lock before it fails.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "mcp.maxListPages",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Most `tools/list` pages one MCP server may return before the listing fails.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "mcp.writeQueueDepth",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "32",
        doc: "Most outgoing messages queued for one MCP stdio server's stdin. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "mcp.diagnosticLines",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "10",
        doc: "Most error-level log lines kept per MCP server for `frank mcp list`. The oldest go first.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "mcp.messageLimit",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "200",
        doc: "Most `notifications/message` texts kept per MCP server until they are taken. The oldest go first.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "mcp.idleStopSecs",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds a stdio MCP server may run with no call in flight before frank stops its process. The next call starts it again. A stopped server keeps its tools and its client, so the model sees no change. 0 never stops a server for idleness. Only servers started in this run are affected; a frank row is not stopped this way.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let mcp = settings.get::<McpSettings>();
    Some(match id {
        "mcp.responseMaxBytes" => mcp.max_body_bytes.to_string(),
        "mcp.commandOutputMaxBytes" => mcp.command_output_max_bytes.to_string(),
        "mcp.stdioLineMaxBytes" => mcp.stdio_line_max_bytes.to_string(),
        "mcp.oauthRefreshTimeoutSecs" => mcp.oauth_refresh_timeout_secs.to_string(),
        "mcp.oauthLockWaitSecs" => mcp.oauth_lock_wait_secs.to_string(),
        "mcp.maxListPages" => mcp.max_list_pages.to_string(),
        "mcp.writeQueueDepth" => mcp.write_queue_depth.to_string(),
        "mcp.diagnosticLines" => mcp.diagnostic_lines.to_string(),
        "mcp.messageLimit" => mcp.message_limit.to_string(),
        "mcp.idleStopSecs" => mcp.idle_stop_secs.to_string(),
        _ => return None,
    })
}

impl Group for McpSettings {
    type Doc = Settings;
    const KEY: &'static str = "mcp";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"responseMaxBytes = 52428800
commandOutputMaxBytes = 52428800
stdioLineMaxBytes = 52428800
oauthRefreshTimeoutSecs = 15
oauthLockWaitSecs = 30
maxListPages = 1000
writeQueueDepth = 32
diagnosticLines = 10
messageLimit = 200
idleStopSecs = 60
"#;
}
