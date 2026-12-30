//! The tool contract (L1): what a tool returns, the trait a tool implements, and the loop's
//! tool-call limits.
//!
//! The M1 surface leaves out request preparation, per-tool execution modes and `AgentMessage`
//! custom messages. The provider seam, `StreamFn`, stays in the agent's `stream` module, which is
//! where the retry error it names lives.

use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;

use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// A boxed future that borrows for `'a`. Not `Send`: the stream holds a `&mut dyn FnMut`
/// across awaits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Reports a partial result while a tool runs. It borrows for the call, so it cannot outlive
/// the future that runs the tool.
pub type ToolUpdate<'a> = &'a dyn Fn(AgentToolResult);

/// What a tool returns to the loop. `terminate` asks the loop to stop after this batch when
/// every result in the batch sets it.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentToolResult {
    pub content: Vec<UserContent>,
    pub details: Option<Value>,
    pub is_error: bool,
    pub terminate: bool,
}

impl AgentToolResult {
    /// An error result carrying `message` as its text. Used for unknown tools, invalid
    /// arguments, aborts, and tool execution errors: the model sees the failure and continues.
    pub fn error(message: String) -> Self {
        Self {
            content: vec![UserContent::Text(TextContent { text: message })],
            details: None,
            is_error: true,
            terminate: false,
        }
    }
}

/// The signals one tool call runs with. `cancel` stops the call and whatever it started.
/// `steer` fires when a steering message is queued while the call runs, and never cancels
/// anything: a tool that can end its work cheaply returns early saying a message arrived, one
/// that can make itself cheap (a shell that backgrounds itself) does that, and one that can do
/// neither ignores it and finishes. `steer` also fires for a pure wait when an earlier call of the
/// same reply did not run. `steer_note` then names that call and why, and it is unset when a message
/// fired the signal.
#[derive(Clone, Copy)]
pub struct CallSignals<'a> {
    pub cancel: &'a CancellationToken,
    pub steer: &'a CancellationToken,
    pub steer_note: &'a OnceLock<String>,
}

impl CallSignals<'_> {
    /// What a wait answers when an earlier call of the same reply did not run and so ended it. `None`
    /// when a message fired `steer`.
    pub fn unrun_notice(&self) -> Option<String> {
        let note = self.steer_note.get()?;
        Some(format!(
            "An earlier call of this reply did not run, so the wait ended. The call's result is above. {note}"
        ))
    }
}

/// When a queued steering message reaches a call that has a side effect. `Immediate` tells it at
/// once, so a shell backgrounds itself and the message reaches the model now. `Wait` spares it,
/// so it finishes first; a pure wait is cut short either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InterruptMode {
    #[default]
    Immediate,
    Wait,
}

/// A tool the agent can run. `definition` is what the model sees; `execute` runs one call.
/// `Err` from `execute` becomes an error result carrying the error's message.
pub trait AgentTool {
    fn definition(&self) -> &Tool;

    /// The definition offered to the model, when it differs from the held one. A call is still
    /// validated against `definition`, so a requirement the model should satisfy to make a valid
    /// call may live here without changing what the harness accepts from the wire.
    fn offered_definition(&self) -> &Tool {
        self.definition()
    }

    /// Whether the model is offered this tool. A tool that is not offered still answers a call
    /// that names it, so a model that calls it anyway gets the tool's own refusal instead of
    /// `not found`.
    fn offered(&self) -> bool {
        true
    }

    /// Whether this tool joins a session's stored offer when `offered()` is true. A plain
    /// built-in or a device `load_tools` loaded joins it; a direct MCP or extension tool does not,
    /// so a server connecting late does not rewrite a running chat's list.
    fn joins_offer(&self) -> bool {
        true
    }

    /// Rewrites the raw arguments before they are validated against `definition`.
    fn prepare_arguments(&self, args: JsonObject) -> JsonObject {
        args
    }

    /// Whether this call may run alongside the other calls of its batch. A tool that changes
    /// shared state for these arguments returns false.
    fn is_concurrency_safe(&self, _arguments: &JsonObject) -> bool {
        true
    }

    /// The longest one call may run, when the tool declares a budget.
    fn timeout(&self) -> Option<Duration> {
        None
    }

    /// Whether a queued steering message, or an earlier call of the reply that did not run, ends this
    /// call at once. A pure wait says yes, in both interrupt modes: it has nothing to finish, so the
    /// loop stops it within one poll and the message reaches the model now. A call with a side effect
    /// says no, the default, so it runs to its end, or reacts to `CallSignals::steer` by making itself
    /// cheap.
    fn interruptible(&self, _arguments: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>>;

    /// Runs one call with both its signals. The default hands `cancel` to `execute`, so a tool
    /// that never reacts to a queued message writes only `execute`.
    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        self.execute(call_id, args, signals.cancel, on_update)
    }
}

/// The loop's tool-call limits, from the `[loop]` settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPolicy {
    /// Most calls in flight at once. A call that is not concurrency-safe waits for the calls
    /// before it and runs alone; every later call waits for it. 1 runs every call in turn.
    pub max_parallel_calls: usize,
    /// Budget per call. `Some` overrides the budget a tool declares; `None` leaves each tool's own.
    pub timeout: Option<Duration>,
    /// Consecutive repeats of one call, or full rounds of a cycle, that each add a reminder. Empty disables the reminder.
    pub repeat_thresholds: Vec<usize>,
    /// Most characters of a repeated call's arguments quoted in the detailed reminder.
    pub repeat_preview_chars: usize,
    /// Longest cycle of tool calls the repeat reminder looks for. 0 or 1 turns cycles off.
    pub repeat_cycle_longest: usize,
    /// How long a timed-out call gets to stop after it is cancelled. Zero answers at once.
    pub stop_grace: Duration,
    /// How often a running batch asks whether a steering message is queued. Zero asks once, when
    /// the batch starts.
    pub steer_poll: Duration,
    /// Whether a queued steering message also reaches a call with a side effect, from
    /// `chat.interruptMode`.
    pub interrupt_mode: InterruptMode,
}

impl Default for ToolPolicy {
    fn default() -> Self {
        Self {
            max_parallel_calls: 10,
            timeout: None,
            repeat_thresholds: vec![3, 5, 8],
            repeat_preview_chars: 500,
            repeat_cycle_longest: 4,
            stop_grace: Duration::from_secs(5),
            steer_poll: Duration::from_millis(250),
            interrupt_mode: InterruptMode::Immediate,
        }
    }
}
