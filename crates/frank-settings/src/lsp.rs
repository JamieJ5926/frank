use super::*;

/// The `[lsp]` table of the settings layers: the language servers the `lsp` tool drives and their limits.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LspSettings {
    /// Language servers by language name.
    pub servers: BTreeMap<String, LspServer>,
    /// Milliseconds `initialize`, or one request to a language server that has not reported ready, may take.
    pub request_timeout_ms: u64,
    /// Milliseconds after initialize during which an empty answer from a server that has not reported `experimental/serverStatus` is retried.
    pub startup_wait_ms: u64,
    /// Milliseconds one `lsp` call may spend waiting for its language server. A ready server gets all the time left; at the bound the tool says the server is still loading.
    pub ready_wait_ms: u64,
    /// Most bytes one language-server message body may hold. A larger body fails the session.
    pub max_payload_bytes: usize,
    /// Seconds after the last `lsp` call ends before its language server stops. 0 never stops it for idleness.
    pub idle_stop_secs: u64,
    /// Most new language-server errors a chat turn is told about before it ends. 0 turns it off.
    pub turn_end_notes: usize,
    /// Milliseconds the end of a turn may wait for those errors. 0 turns the check off.
    pub turn_end_wait_ms: u64,
}

/// One language server: the argv that starts it, the files it serves, and the options it starts with.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LspServer {
    /// The argv that starts the server. The first element is the program.
    pub command: Vec<String>,
    /// File globs this server answers for. A pattern with no slash matches the file name, so `*.rs` matches `src/main.rs`.
    pub globs: Vec<String>,
    /// Sent as `initializationOptions` in the server's `initialize` request. Its keys are the server's own settings.
    pub initialization_options: Option<serde_json::Value>,
    /// Starts the server in the background at the first `edit` or `write` of one of its files in an interactive chat.
    #[serde(default)]
    pub start_on_edit: bool,
}

/// The keys one `[lsp.servers.<name>]` row holds, spelled as the settings file spells them.
pub const SERVER_FIELDS: &[&str] = &["command", "globs", "initializationOptions", "startOnEdit"];

/// The pattern below stops compiling when a field is added to `LspServer` or renamed.
const _: fn(&LspServer) = |row| {
    let LspServer {
        command: _,
        globs: _,
        initialization_options: _,
        start_on_edit: _,
    } = row;
};

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "lsp.servers",
        category: Category::Tools,
        ty: SettingTy::Table("server"),
        default: r#"{go = {command = ["gopls"], globs = ["*.go"], startOnEdit = true}, python = {command = ["pyright-langserver", "--stdio"], globs = ["*.py", "*.pyi"], startOnEdit = true}, rust = {command = ["rust-analyzer"], globs = ["*.rs"], initializationOptions = {checkOnSave = false, cargo = {buildScripts = {enable = false}}, procMacro = {enable = false}, cachePriming = {enable = false}}, startOnEdit = false}, typescript = {command = ["typescript-language-server", "--stdio"], globs = ["*.ts", "*.tsx"], startOnEdit = true}}"#,
        doc: "The language servers the `lsp` tool drives, by language name. Each row has `command`, the argv that starts the server, and `globs`, the file globs it answers for. An optional `initializationOptions` table is sent in the server's `initialize` request; the Rust row turns off rust-analyzer's save-time `cargo check`, its build-script and proc-macro build, and its cache priming, so the `lsp` tool does not compile the workspace. Rust diagnostics come from rust-analyzer's own analysis, so a compiler-only error such as a borrow-check error may not appear in `diagnostics`, and symbols defined by a proc macro or a build script, such as derive-generated impls, do not resolve. `startOnEdit = true` starts the server in the background at the first successful `edit` or `write` of one of its files in an interactive chat, so the turn-end check (`lsp.turnEndNotes`) has a server to ask; a program that is not installed is skipped without a message. It is on for Go, Python and TypeScript, and off for Rust, because rust-analyzer takes about 3 GB per worktree. A row without the key counts as off. The defaults cover Go, Python, Rust, and TypeScript. A project file may override one language's command and keep the other languages.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lsp.requestTimeoutMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "10000",
        doc: "Milliseconds `initialize`, or one request to a language server that has not reported ready, may take; a server that has reported `experimental/serverStatus` quiescent gets all the time left in the call (`lsp.readyWaitMs`) instead. 0 counts as 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lsp.startupWaitMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "15000",
        doc: "Milliseconds after initialize during which an empty answer from a server that has not reported `experimental/serverStatus` is retried. 0 counts as 1. Servers start on the first `lsp` call, or at the first edit of one of their files when their `lsp.servers` row sets `startOnEdit`, not at frank startup. Also how long a server that only pushes its errors must push nothing before the turn-end check takes a file as clean.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lsp.readyWaitMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "300000",
        doc: "Milliseconds one `lsp` call may spend waiting for its language server: a server that has reported `experimental/serverStatus` quiescent gets all the time left, and an empty answer or timed-out request from a busy server, or a request that times out as the server becomes ready, is sent again. At the bound the tool says the server is still loading instead of `no definition found`; the default 300000 covers the 124.8 s and 261.1 s rust-analyzer load measured on cold worktrees.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lsp.maxPayloadBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "16777216",
        doc: "Most bytes one language-server message body may hold. A larger body fails that server's session.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lsp.idleStopSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds after the last `lsp` call ends before its language server is stopped; the next call starts it again. A server also stops when no session holds it. Sessions in one checkout that use the same `lsp.servers` row share one server. 0 never stops a server for idleness.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lsp.turnEndNotes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "3",
        doc: "Most new language-server errors an interactive chat turn is told about before it ends, once per prompt, for the files it changed with `edit` or `write`. A server whose `lsp.servers` row sets `startOnEdit` is started when it is not running; any other server is asked only when it is already running. A server without pull diagnostics (`textDocument/diagnostic`), such as typescript-language-server, is read from the errors it pushes. Never in lanes or `frank -p`. 0 turns it off.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lsp.turnEndWaitMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "1500",
        doc: "Milliseconds the end of a turn may wait for those errors, over all its files together. At the bound the turn ends with the errors received so far; a `startOnEdit` server goes on in the background, at most `lsp.readyWaitMs` per file, and its errors come at the end of the next turn. With no running or starting server there is no wait. 0 turns the check off.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

impl Group for LspSettings {
    type Doc = Settings;
    const KEY: &'static str = "lsp";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Language servers the `lsp` tool drives, by language name. A server starts on the first `lsp` call, or at
# the first edit of one of its files when its row sets `startOnEdit`.
requestTimeoutMs = 10000
startupWaitMs = 15000
readyWaitMs = 300000
maxPayloadBytes = 16777216
idleStopSecs = 60
turnEndNotes = 3
turnEndWaitMs = 1500

[servers.rust]
command = ["rust-analyzer"]
globs = ["*.rs"]
startOnEdit = false

[servers.rust.initializationOptions]
checkOnSave = false
procMacro = { enable = false }
cachePriming = { enable = false }

[servers.rust.initializationOptions.cargo.buildScripts]
enable = false

[servers.typescript]
command = ["typescript-language-server", "--stdio"]
globs = ["*.ts", "*.tsx"]
startOnEdit = true

[servers.go]
command = ["gopls"]
globs = ["*.go"]
startOnEdit = true

[servers.python]
command = ["pyright-langserver", "--stdio"]
globs = ["*.py", "*.pyi"]
startOnEdit = true
"#;
}

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let lsp = settings.get::<LspSettings>();
    Some(match id {
        "lsp.servers" => {
            let servers: BTreeMap<&str, serde_json::Value> = lsp
                .servers
                .iter()
                .map(|(name, server)| {
                    let mut row = serde_json::json!({ "command": server.command, "globs": server.globs, "startOnEdit": server.start_on_edit });
                    if let Some(options) = &server.initialization_options {
                        row["initializationOptions"] = options.clone();
                    }
                    (name.as_str(), row)
                })
                .collect();
            serde_json::to_string(&servers).unwrap_or_else(|_| "{}".to_owned())
        }
        "lsp.requestTimeoutMs" => lsp.request_timeout_ms.to_string(),
        "lsp.startupWaitMs" => lsp.startup_wait_ms.to_string(),
        "lsp.readyWaitMs" => lsp.ready_wait_ms.to_string(),
        "lsp.maxPayloadBytes" => lsp.max_payload_bytes.to_string(),
        "lsp.idleStopSecs" => lsp.idle_stop_secs.to_string(),
        "lsp.turnEndNotes" => lsp.turn_end_notes.to_string(),
        "lsp.turnEndWaitMs" => lsp.turn_end_wait_ms.to_string(),
        _ => return None,
    })
}
