use std::collections::BTreeMap;
use std::path::PathBuf;

use frank_types::{ApprovalMode, ThinkingLevel};
use serde::{Deserialize, Serialize};

use crate::protocol::*;

/// An MCP server an editor gives one session (ACP `mcpServers`). It connects for that session only and
/// is never written to `mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "camelCase")]
pub enum McpServerSpec {
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenRequest {
    pub cwd: PathBuf,
    pub target: Target,
    pub session_dir: Option<PathBuf>,
    /// `--session-id`: open the session with this exact id, or create one with it when none has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub no_session: bool,
    pub model: Option<String>,
    pub trust: Option<bool>,
    /// The launch `--thinking`, applied when the daemon builds or attaches the session. It wins
    /// over the session's saved level, as the flag does in print mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    /// The launch `--approval-mode`, applied when the daemon builds the session. A session built
    /// without it keeps `tools.approvalMode`, and one the daemon already holds keeps the mode it
    /// was built with. Always-ask holds a call only when no per-tool policy decides it first, so a session
    /// opened with always-ask for an untrusted sender must be built with no per-tool allow and no permission
    /// hook that allows: the channel router relies on it (docs/rpc.md, Channel sessions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    /// The name `--name` or `--title` gave. The session sanitizes it as `/title` does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The profile this session runs over `activeProfile`: `--profile` or `FRANK_PROFILE`. Absent
    /// keeps the daemon's own `activeProfile`, as a session opened before the flag existed did, and
    /// a session opened with one passes it to every lane it spawns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The chat screen opened this request. A session the daemon holds that records the
    /// `printProfile` moves to `activeProfile` for an interactive open; a print run that continues
    /// it keeps the recorded profile (docs/rpc.md, Open).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
    /// The `--models` list that replaces `enabledModels` for this session. Absent keeps the setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_models: Option<Vec<String>>,
    /// `--no-context-files`: the session loads no context files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_context_files: bool,
    /// `--no-skills`: the session loads no skills.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_skills: bool,
    /// `--no-prompt-templates`: the session loads no prompt templates.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_prompt_templates: bool,
    /// `--no-themes`: the session's chat uses the built-in look.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_themes: bool,
    /// `--no-extensions`: the session loads no TypeScript extensions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_extensions: bool,
    /// `--no-mcp`: the session starts no MCP servers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_mcp: bool,
    /// `--offline`: the session starts no MCP servers and does its startup network work offline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offline: bool,
    /// The MCP servers the editor gives this session. They connect beside the configured servers; one
    /// with a configured server's name replaces that server for the session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<McpServerSpec>,
    /// The client's build sha, so the daemon can tell which build each attached chat runs. Absent
    /// from a client that does not report one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// The byte budget of the transcript window the attach reply carries. Absent from a client that
    /// does not send it, and the daemon then uses its own cap as today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<usize>,
}
