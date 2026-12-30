use crate::{
    AssistantMessage, AssistantMessageEvent, JsonObject, Message, ToolResultMessage, UserContent,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Names the piece of a request whose bytes moved since the previous request. A list piece carries
/// its position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "part",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum PrefixSlot {
    /// The model the request is sent to. A cache is per model, so a switch re-bills the prompt even when its bytes repeat.
    Model,
    System,
    Tool {
        index: usize,
    },
    Message {
        index: usize,
    },
}

/// A brief edit a running task child takes: the first user message equal to `before` becomes
/// `after`, so the next model request sees the corrected brief. `section`, `old` and `new` name the
/// heading and its text before and after, for the journal and the chat.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BriefEdit {
    pub before: String,
    pub after: String,
    pub section: String,
    pub old: String,
    pub new: String,
}

/// One event of an agent run, in the order the loop emits them. The serde shape matches
/// `Message` and `AssistantMessageEvent`: a `type` tag, snake_case variants, camelCase fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AgentEvent {
    AgentStart,
    AgentEnd {
        messages: Vec<Message>,
    },
    TurnStart,
    TurnEnd {
        message: AssistantMessage,
        tool_results: Vec<ToolResultMessage>,
    },
    /// The upstream `auto_retry_start`: a transient provider failure will be retried after `delay_ms`.
    /// `attempt` is 1 for the first retry; `error_message` is the failure that caused it.
    RetryScheduled {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        error_message: String,
    },
    /// The upstream `auto_retry_end`: the retry sequence ended, with success or the final error.
    RetryFinished {
        success: bool,
        attempt: u32,
        final_error: Option<String>,
    },
    /// A compaction's summary call has started: nothing else is emitted until the compaction
    /// lands or fails.
    CompactionStart,
    /// A compaction landed in the session: the summary replaced the older turns. `timestamp` is the
    /// session entry's own, so a replay finds the entry this event describes. `tokens_after` is an
    /// estimate of the context the summary and the kept messages make.
    Compaction {
        tokens_before: u64,
        tokens_after: Option<u64>,
        timestamp: String,
    },
    /// The chat's note that the fixed context (the system prompt and tool schemas) is past the
    /// compaction threshold, so no compaction can bring the context under it. The session holds the
    /// same note (`fixed_context_note`), so a reattach shows it as history.
    FixedContextNote {
        note: String,
    },
    MessageStart {
        message: Message,
    },
    /// One stream event. Its `partial` is the reply so far (the upstream carries it as a `message`
    /// field beside the event; here the event already holds it).
    MessageUpdate {
        event: AssistantMessageEvent,
    },
    MessageEnd {
        message: Message,
    },
    /// The complete typed request sent to a model, recorded before streaming starts. The
    /// coding layer persists it as a keyless replay record.
    RequestEnvelope {
        model: String,
        api: String,
        provider: String,
        thinking_level: crate::ThinkingLevel,
        /// How many messages the request carried. The `context` message list is empty unless the
        /// session is recording the full request, so the count cannot be read from that list.
        #[serde(default)]
        message_count: usize,
        context: crate::Context,
    },
    Call {
        call: crate::Call,
    },
    /// One request's cacheable prefix measured against the previous request's. Emitted before the
    /// request it describes, once per model call after the first of a session.
    CachePrefix {
        /// True when the previous request's whole prefix repeats unchanged.
        same: bool,
        /// The piece that first differs. `None` when `same`.
        at: Option<PrefixSlot>,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: JsonObject,
        /// True for a call a running tool made as a nested call, set where the loop forwards it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        nested: bool,
    },
    /// One partial result a running tool reported through its `on_update` callback.
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        args: JsonObject,
        content: Vec<UserContent>,
        details: Option<Value>,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: ToolResultMessage,
        /// Wall time of `execute`, as on the result message; `None` if the call never ran.
        duration_ms: Option<u64>,
        /// True for a call a running tool made as a nested call, set where the loop forwards it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        nested: bool,
    },
    /// A queued brief edit, applied before the next model request when `applied`, or not applied
    /// when no user message equals its `before` text. `message_timestamp` is the timestamp of the
    /// message the run edited, which names it where the same text stands twice.
    BriefAmended {
        edit: BriefEdit,
        applied: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_timestamp: Option<u64>,
    },
}

impl AgentEvent {
    /// Marks a nested call's start or end as nested. Every other event is left as it is.
    pub fn mark_nested(&mut self) {
        if let Self::ToolExecutionStart { nested, .. } | Self::ToolExecutionEnd { nested, .. } =
            self
        {
            *nested = true;
        }
    }
}
