//! Extension wire types (L0). The wire is MCP plus a `frank` capability under
//! `capabilities.experimental`; these types are that capability's objects, the
//! method names, and the `frank/*` params and answers.

use frank_types::hook::HookEvent;
use frank_types::{AgentEvent, JsonObject, UserContent};
use serde::{Deserialize, Serialize};

/// The protocol this Frank speaks. An extension must answer the same number.
pub const PROTOCOL: u32 = 1;
/// The key under `capabilities.experimental` on both sides of `initialize`.
pub const CAPABILITY: &str = "frank";
/// Method names.
pub const HOOK: &str = "frank/hook";
pub const COMMAND: &str = "frank/command";
pub const EVENT: &str = "frank/event";
pub const TOOLS_CALL: &str = "frank/tools/call";
pub const TOOLS_CONCURRENCY: &str = "frank/tools/concurrency";
pub const OUTPUT: &str = "frank/output";
/// `_meta` keys on the host's `tools/call` to an extension.
pub const META_SESSION_ID: &str = "frank/sessionId";
pub const META_TOOL_CALL_ID: &str = "frank/toolCallId";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostCaps {
    pub protocol: u32,
    pub hooks: Vec<HookEvent>,
    pub events: Vec<EventName>,
    pub host_tools: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtCaps {
    pub protocol: u32,
    #[serde(default)]
    pub hooks: Vec<HookEvent>,
    #[serde(default)]
    pub events: Vec<EventName>,
    #[serde(default)]
    pub commands: Vec<CommandSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<ExtTab>,
    #[serde(default)]
    pub roots: ResourceRoots,
}

/// A panel tab an extension publishes: its own id, its title, and the rows it draws.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtTab {
    /// The extension's own id for the tab: 1 to 32 ASCII lowercase letters, digits, `_`, `-` or `.`.
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
}

/// Most bytes an extension tab id may hold.
pub const TAB_ID_MAX: usize = 32;

/// Whether `id` may be one segment of a tab id: 1 to 32 ASCII lowercase letters, digits, `_`, `-`
/// or `.`. A declared tab id is one segment; a registry id is `ext.<extension>.<id>`, two.
pub fn tab_id_ok(id: &str) -> bool {
    id.len() <= TAB_ID_MAX
        && !id.is_empty()
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-' | b'.')
        })
}

/// The `type` tag of each `AgentEvent` variant, one arm per variant, and the five session tags.
/// `EventName::of` must stay exhaustive over `AgentEvent`, so a new variant fails to compile here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventName {
    AgentStart,
    AgentEnd,
    TurnStart,
    TurnEnd,
    RetryScheduled,
    RetryFinished,
    CompactionStart,
    Compaction,
    FixedContextNote,
    MessageStart,
    MessageUpdate,
    MessageEnd,
    Call,
    RequestEnvelope,
    CachePrefix,
    ToolExecutionStart,
    ToolExecutionUpdate,
    ToolExecutionEnd,
    BriefAmended,
    ModelSelect,
    ThinkingLevelSelect,
    SessionInfoChanged,
    McpServersChange,
    AgentSettled,
}

/// A session event an extension may observe: observe-only, so no answer goes back. Each variant's
/// tag is `name()`, and that tag is the extension name of its `HOOK_TABLE` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SessionEvent {
    /// The model is selected. `model` is `provider/id`.
    ModelSelect {
        model: String,
        previous_model: Option<String>,
    },
    /// The thinking level is selected, as the wire name the settings use.
    ThinkingLevelSelect {
        level: String,
        previous_level: String,
    },
    /// The session name changes.
    SessionInfoChanged { name: Option<String> },
    /// The names of every registered MCP server after the change.
    McpServersChange { servers: Vec<String> },
    /// The agent settles; `aborted` is true when the turn was aborted.
    AgentSettled { aborted: bool },
}

impl SessionEvent {
    pub fn name(&self) -> EventName {
        match self {
            Self::ModelSelect { .. } => EventName::ModelSelect,
            Self::ThinkingLevelSelect { .. } => EventName::ThinkingLevelSelect,
            Self::SessionInfoChanged { .. } => EventName::SessionInfoChanged,
            Self::McpServersChange { .. } => EventName::McpServersChange,
            Self::AgentSettled { .. } => EventName::AgentSettled,
        }
    }
}

/// The payload of `frank/event`: an agent event or a session event. The two tag sets do not overlap,
/// so an untagged parse is unambiguous.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
// A parse wrapper, built once per notice: boxing the agent event would change every SDK match.
#[allow(clippy::large_enum_variant)]
pub enum ExtEvent {
    Agent(AgentEvent),
    Session(SessionEvent),
}

impl EventName {
    /// One arm per `AgentEvent` variant, so the match is exhaustive by construction.
    pub fn of(event: &AgentEvent) -> Self {
        match event {
            AgentEvent::AgentStart => Self::AgentStart,
            AgentEvent::AgentEnd { .. } => Self::AgentEnd,
            AgentEvent::TurnStart => Self::TurnStart,
            AgentEvent::TurnEnd { .. } => Self::TurnEnd,
            AgentEvent::RetryScheduled { .. } => Self::RetryScheduled,
            AgentEvent::RetryFinished { .. } => Self::RetryFinished,
            AgentEvent::CompactionStart => Self::CompactionStart,
            AgentEvent::Compaction { .. } => Self::Compaction,
            AgentEvent::FixedContextNote { .. } => Self::FixedContextNote,
            AgentEvent::MessageStart { .. } => Self::MessageStart,
            AgentEvent::MessageUpdate { .. } => Self::MessageUpdate,
            AgentEvent::MessageEnd { .. } => Self::MessageEnd,
            AgentEvent::Call { .. } => Self::Call,
            AgentEvent::RequestEnvelope { .. } => Self::RequestEnvelope,
            AgentEvent::CachePrefix { .. } => Self::CachePrefix,
            AgentEvent::ToolExecutionStart { .. } => Self::ToolExecutionStart,
            AgentEvent::ToolExecutionUpdate { .. } => Self::ToolExecutionUpdate,
            AgentEvent::ToolExecutionEnd { .. } => Self::ToolExecutionEnd,
            AgentEvent::BriefAmended { .. } => Self::BriefAmended,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum CommandReply {
    Text { text: String },
    Turn { prompt: String },
}

/// Absolute directories an extension supplies resources from: each entry is a directory the host
/// loads as a skill root, a prompt-template root or a seat root. `seats` and `themes` are carried
/// and recorded but no lane reads them yet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResourceRoots {
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub seats: Vec<String>,
    #[serde(default)]
    pub themes: Vec<String>,
    /// Directories an extension's prompt templates load from.
    #[serde(default)]
    pub prompts: Vec<String>,
    /// Directories an extension's agent files (seats) load from.
    #[serde(default)]
    pub agents: Vec<String>,
}

/// `frank/command` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandRequest {
    pub session_id: String,
    pub name: String,
    pub args: String,
}

/// `frank/event` params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventNotice {
    pub session_id: String,
    pub event: ExtEvent,
}

/// `frank/tools/call` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostToolCall {
    pub session_id: String,
    pub name: String,
    pub arguments: JsonObject,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
}

/// `frank/tools/concurrency` params: the calls of one host batch, classified before any of them runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostConcurrency {
    pub session_id: String,
    pub calls: Vec<HostConcurrencyCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
}

/// One call of a `frank/tools/concurrency` batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostConcurrencyCall {
    pub name: String,
    pub arguments: JsonObject,
}

/// The `frank/tools/concurrency` answer: one flag per call in input order, true when the call may run
/// beside the other calls of its batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostConcurrencyAnswer {
    pub safe: Vec<bool>,
}

/// `frank/output` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolOutput {
    pub call_id: u64,
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace: bool,
}

/// The `CallToolResult` fields Frank reads and writes: an extension's `tools/call` answer and the
/// host's `frank/tools/call` answer. Lenient, because it is an MCP shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResult {
    pub content: Vec<UserContent>,
    #[serde(default)]
    pub is_error: bool,
}

