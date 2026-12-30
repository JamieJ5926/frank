//! Hook contracts (L0).
//!
//! Source: old Frank `crates/frank_contracts/src/hook/events.rs` @ 4d0392bdd, lines 10-22, kept per
//! Decision Log D2 (2026-10-22): the Claude-spec names only, plus `SessionEnd`. D2 drops the donor's
//! catalog and upstream event variants and its `DONOR_EVENT_MAP`. The event-to-answer rules live in one
//! table, `HOOK_TABLE`.

use crate::{AssistantMessage, JsonObject, Message, ToolCall, Usage, UserContent};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookOutcome {
    Allowed,
    Refused,
    TimedOut,
    Failed,
}

/// A hook event a user names in config. The names are the Claude spec's, kept because that is what
/// a user writes, plus `SessionEnd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum HookEvent {
    /// A session begins.
    SessionStart,
    /// The user submits a prompt, before the model sees it.
    UserPromptSubmit,
    /// A tool call is about to run.
    PreToolUse,
    /// A tool call has finished.
    PostToolUse,
    /// A permission is being requested for an action.
    PermissionRequest,
    /// The turn is about to end.
    Stop,
    /// The session is shutting down.
    SessionEnd,
    /// The model is selected. Observe only: the extension gets the event and sends no answer.
    ModelSelect,
    /// The thinking level is selected. Observe only: the extension gets the event and sends no answer.
    ThinkingLevelSelect,
    /// The session name changes. Observe only: the extension gets the event and sends no answer.
    SessionInfoChanged,
    /// The set of registered MCP servers changes. Observe only: the extension gets the event and
    /// sends no answer.
    McpServersChange,
    /// The agent settles, after a turn or an abort. Observe only: the extension gets the event and
    /// sends no answer.
    AgentSettled,
    /// A model request is about to be sent; the answer may replace its messages.
    Context,
    /// A model request is about to be sent; the answer may replace its system prompt and messages.
    ContextWithSystem,
    /// The session is about to move in its tree; the answer may cancel the move or summarise the
    /// branch left behind.
    SessionBeforeTree,
    /// The user runs a shell command; the answer may stand in for its result.
    UserBash,
}

impl HookEvent {
    /// The band the panel draws this event under: the hooks before a tool runs, the hooks after it,
    /// and every other event.
    pub fn band(self) -> HookBand {
        match self {
            Self::PreToolUse => HookBand::Pre,
            Self::PostToolUse => HookBand::Post,
            Self::SessionStart
            | Self::UserPromptSubmit
            | Self::PermissionRequest
            | Self::Stop
            | Self::SessionEnd
            | Self::ModelSelect
            | Self::ThinkingLevelSelect
            | Self::SessionInfoChanged
            | Self::McpServersChange
            | Self::AgentSettled
            | Self::Context
            | Self::ContextWithSystem
            | Self::SessionBeforeTree
            | Self::UserBash => HookBand::Other,
        }
    }

    /// This event's row in `HOOK_TABLE`.
    pub fn row(self) -> &'static HookRow {
        HOOK_TABLE
            .iter()
            .find(|row| row.event == self)
            .expect("every HookEvent has a HOOK_TABLE row")
    }

    /// The event's config name, as `mcp.json` and the panel write it.
    pub fn wire(self) -> &'static str {
        self.row().wire
    }

    /// Whether this event allows the answer `output`.
    pub fn accepts(self, output: &HookOutput) -> bool {
        self.row().accepts.contains(&output.kind())
    }

    /// The panel's verdict on one answer: `Refused` for a block the event takes, with its reason,
    /// `Allowed` for any other answer it takes, and `Failed` for an answer its row does not accept.
    pub fn judge(self, output: &HookOutput) -> (HookOutcome, Option<String>) {
        if !self.accepts(output) {
            return (HookOutcome::Failed, None);
        }
        match output {
            HookOutput::Block { reason } => (
                HookOutcome::Refused,
                (!reason.is_empty()).then(|| reason.clone()),
            ),
            _ => (HookOutcome::Allowed, None),
        }
    }
}

impl std::fmt::Display for HookEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.wire())
    }
}

/// The three bands a panel groups hooks into, in draw order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HookBand {
    Pre,
    Post,
    Other,
}

/// The kinds of answer a hook can give. `HookOutput::kind` names the kind of each answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerKind {
    Pass,
    Rewrite,
    Block,
    Edit,
    Context,
    Transform,
    Messages,
    System,
    Tree,
    BashResult,
}

impl AnswerKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Rewrite => "rewrite",
            Self::Block => "block",
            Self::Edit => "edit",
            Self::Context => "context",
            Self::Transform => "transform",
            Self::Messages => "messages",
            Self::System => "system",
            Self::Tree => "tree",
            Self::BashResult => "bashResult",
        }
    }
}

/// One event's row in `HOOK_TABLE`: its config name, its extension event name, the answers it accepts,
/// and whether the host waits for the answer.
pub struct HookRow {
    pub event: HookEvent,
    pub wire: &'static str,
    pub extension_name: Option<&'static str>,
    pub accepts: &'static [AnswerKind],
    /// The host waits for this answer before continuing. For `SessionEnd`, the wait is bounded by
    /// `extensions.hookTimeoutMs`, and the child does not stop until it ends.
    pub awaited: bool,
}

/// Every hook event, with its config name, extension name, accepted answers and wait mode. The one source
/// of truth for which answers each event allows.
pub const HOOK_TABLE: &[HookRow] = &[
    HookRow {
        event: HookEvent::SessionStart,
        wire: "SessionStart",
        extension_name: Some("session_start"),
        accepts: &[AnswerKind::Pass],
        awaited: true,
    },
    HookRow {
        event: HookEvent::UserPromptSubmit,
        wire: "UserPromptSubmit",
        extension_name: Some("input"),
        accepts: &[
            AnswerKind::Pass,
            AnswerKind::Context,
            AnswerKind::Transform,
            AnswerKind::Block,
        ],
        awaited: true,
    },
    HookRow {
        event: HookEvent::PreToolUse,
        wire: "PreToolUse",
        extension_name: Some("tool_call"),
        accepts: &[
            AnswerKind::Pass,
            AnswerKind::Rewrite,
            AnswerKind::Block,
            AnswerKind::Context,
        ],
        awaited: true,
    },
    HookRow {
        event: HookEvent::PostToolUse,
        wire: "PostToolUse",
        extension_name: Some("tool_result"),
        accepts: &[AnswerKind::Pass, AnswerKind::Edit],
        awaited: true,
    },
    HookRow {
        event: HookEvent::PermissionRequest,
        wire: "PermissionRequest",
        extension_name: None,
        accepts: &[AnswerKind::Pass, AnswerKind::Block],
        awaited: true,
    },
    HookRow {
        event: HookEvent::Stop,
        wire: "Stop",
        extension_name: Some("agent_before_settle"),
        accepts: &[AnswerKind::Pass, AnswerKind::Block],
        awaited: true,
    },
    HookRow {
        event: HookEvent::SessionEnd,
        wire: "SessionEnd",
        extension_name: Some("session_shutdown"),
        accepts: &[AnswerKind::Pass],
        awaited: true,
    },
    HookRow {
        event: HookEvent::ModelSelect,
        wire: "ModelSelect",
        extension_name: Some("model_select"),
        accepts: &[],
        awaited: false,
    },
    HookRow {
        event: HookEvent::ThinkingLevelSelect,
        wire: "ThinkingLevelSelect",
        extension_name: Some("thinking_level_select"),
        accepts: &[],
        awaited: false,
    },
    HookRow {
        event: HookEvent::SessionInfoChanged,
        wire: "SessionInfoChanged",
        extension_name: Some("session_info_changed"),
        accepts: &[],
        awaited: false,
    },
    HookRow {
        event: HookEvent::McpServersChange,
        wire: "McpServersChange",
        extension_name: Some("mcp_servers_change"),
        accepts: &[],
        awaited: false,
    },
    HookRow {
        event: HookEvent::AgentSettled,
        wire: "AgentSettled",
        extension_name: Some("agent_settled"),
        accepts: &[],
        awaited: false,
    },
    HookRow {
        event: HookEvent::Context,
        wire: "Context",
        extension_name: Some("context"),
        accepts: &[AnswerKind::Pass, AnswerKind::Messages],
        awaited: true,
    },
    HookRow {
        event: HookEvent::ContextWithSystem,
        wire: "ContextWithSystem",
        extension_name: Some("context_with_system"),
        accepts: &[AnswerKind::Pass, AnswerKind::Messages, AnswerKind::System],
        awaited: true,
    },
    HookRow {
        event: HookEvent::SessionBeforeTree,
        wire: "SessionBeforeTree",
        extension_name: Some("session_before_tree"),
        accepts: &[AnswerKind::Pass, AnswerKind::Tree],
        awaited: true,
    },
    HookRow {
        event: HookEvent::UserBash,
        wire: "UserBash",
        extension_name: Some("user_bash"),
        accepts: &[AnswerKind::Pass, AnswerKind::BashResult],
        awaited: true,
    },
];

/// `frank/hook` params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HookRequest {
    pub session_id: String,
    pub input: HookInput,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum HookInput {
    SessionStart(SessionStartInput),
    UserPromptSubmit(UserPromptSubmitInput),
    PreToolUse(PreToolUseInput),
    PostToolUse(PostToolUseInput),
    PermissionRequest(PermissionRequestInput),
    Stop(StopInput),
    SessionEnd(SessionEndInput),
    Context(ContextInput),
    ContextWithSystem(ContextWithSystemInput),
    SessionBeforeTree(SessionBeforeTreeInput),
    UserBash(UserBashInput),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionStartInput {
    pub reason: SessionStartReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionStartReason {
    Startup,
    Resume,
    Fork,
    New,
    Restart,
    Reload,
}

/// Where a user prompt came from. `Interactive` is a typed prompt; the rest are prompts Frank sends
/// itself: a lane brief, a WAKE, a YIELD_NUDGE, a goal round, a daemon ask round, a plan's execute prompt, or a
/// command's own prompt (an extension command or a `/loop` run).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PromptSource {
    #[default]
    Interactive,
    LaneBrief,
    Wake,
    Nudge,
    Goal,
    /// A daemon ask round: the user's open ask or the chat's plan.
    Ask,
    Plan,
    /// A command's own prompt, not text the user typed: an extension command's turn or a loop run.
    Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserPromptSubmitInput {
    pub prompt: String,
    pub source: PromptSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreToolUseInput {
    pub tool_call: ToolCall,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PostToolUseInput {
    pub tool_call: ToolCall,
    pub content: Vec<UserContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PermissionRequestInput {
    pub tool_call: ToolCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StopInput {
    pub stop_hook_active: bool,
    pub message: AssistantMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionEndInput {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextInput {
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContextWithSystemInput {
    pub messages: Vec<Message>,
    pub system_prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionBeforeTreeInput {
    pub preparation: TreePreparation,
}

/// The tree move about to happen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TreePreparation {
    pub target_id: String,
    pub old_leaf_id: Option<String>,
    pub common_ancestor_id: Option<String>,
    pub entries_to_summarize: Vec<serde_json::Value>,
    pub user_wants_summary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_instructions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserBashInput {
    pub command: String,
    pub exclude_from_context: bool,
    pub cwd: String,
}

/// A SessionBeforeTree answer: cancel the move, or replace parts of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TreeAnswer {
    #[serde(default)]
    pub cancel: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<TreeSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_instructions: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TreeSummary {
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// The result a UserBash hook gives in place of running the command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UserBashResult {
    pub output: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub cancelled: bool,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_output_path: Option<String>,
}

/// A PostToolUse edit. Each field present replaces that field of the result; a field left out is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResultEdit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<UserContent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// The answer to `frank/hook`. Which variants each event allows is in `HOOK_TABLE`.
/// `Pass {}` is a struct variant so that an extra key is rejected; it still serialises as {"type":"pass"}.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum HookOutput {
    Pass {},
    Rewrite {
        arguments: JsonObject,
    },
    Block {
        reason: String,
    },
    Edit(ResultEdit),
    Context {
        #[serde(rename = "additionalContext")]
        additional_context: String,
    },
    Transform {
        text: String,
    },
    Messages {
        messages: Vec<Message>,
    },
    System {
        #[serde(rename = "systemPrompt")]
        system_prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages: Option<Vec<Message>>,
    },
    Tree(TreeAnswer),
    BashResult(UserBashResult),
}

/// The event each input belongs to.
impl HookInput {
    pub fn event(&self) -> HookEvent {
        match self {
            Self::SessionStart(_) => HookEvent::SessionStart,
            Self::UserPromptSubmit(_) => HookEvent::UserPromptSubmit,
            Self::PreToolUse(_) => HookEvent::PreToolUse,
            Self::PostToolUse(_) => HookEvent::PostToolUse,
            Self::PermissionRequest(_) => HookEvent::PermissionRequest,
            Self::Stop(_) => HookEvent::Stop,
            Self::SessionEnd(_) => HookEvent::SessionEnd,
            Self::Context(_) => HookEvent::Context,
            Self::ContextWithSystem(_) => HookEvent::ContextWithSystem,
            Self::SessionBeforeTree(_) => HookEvent::SessionBeforeTree,
            Self::UserBash(_) => HookEvent::UserBash,
        }
    }
}

/// The answers to `frank/hook`. Which ones each event allows is in `HOOK_TABLE`.
impl HookOutput {
    pub fn pass() -> Self {
        Self::Pass {}
    }

    pub fn rewrite(arguments: JsonObject) -> Self {
        Self::Rewrite { arguments }
    }

    pub fn block(reason: impl Into<String>) -> Self {
        Self::Block {
            reason: reason.into(),
        }
    }

    pub fn edit(edit: ResultEdit) -> Self {
        Self::Edit(edit)
    }

    pub fn context(additional_context: impl Into<String>) -> Self {
        Self::Context {
            additional_context: additional_context.into(),
        }
    }

    pub fn transform(text: impl Into<String>) -> Self {
        Self::Transform { text: text.into() }
    }

    pub fn messages(messages: Vec<Message>) -> Self {
        Self::Messages { messages }
    }

    pub fn system(system_prompt: impl Into<String>, messages: Option<Vec<Message>>) -> Self {
        Self::System {
            system_prompt: system_prompt.into(),
            messages,
        }
    }

    pub fn kind(&self) -> AnswerKind {
        match self {
            Self::Pass {} => AnswerKind::Pass,
            Self::Rewrite { .. } => AnswerKind::Rewrite,
            Self::Block { .. } => AnswerKind::Block,
            Self::Edit(_) => AnswerKind::Edit,
            Self::Context { .. } => AnswerKind::Context,
            Self::Transform { .. } => AnswerKind::Transform,
            Self::Messages { .. } => AnswerKind::Messages,
            Self::System { .. } => AnswerKind::System,
            Self::Tree(_) => AnswerKind::Tree,
            Self::BashResult(_) => AnswerKind::BashResult,
        }
    }
}

