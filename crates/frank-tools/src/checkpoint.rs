//! Context tools: `checkpoint`, `rewind`, `new_context` and `compact`. `checkpoint` marks the branch point
//! the conversation can return to, `rewind` returns there with a short report of what the
//! exploration learned, `new_context` continues in a fresh context from a handoff summary, and
//! `compact` summarises the older turns and goes on with the recent ones.
//!
//! Source: a reference harness's checkpoint.ts (`CheckpointTool`,
//! `RewindTool`) and `packages/coding-agent/src/tools/context-notes.ts` (`NewContextTool`).
//! Reshaped: a tool cannot rebuild the agent's transcript, so each tool queues a `ContextRequest`
//! on the run's `BranchMark` and `Chat::run_turn` applies it once the turn's tool traffic finishes,
//! where the reference harness applies the rewind at `turn_end` inside the session it owns.

use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Message, TextContent, Tool, UserContent};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use frank_session::session::SessionEntry;
use frank_session::session::store::SessionManager;
use frank_tool_api::api::{BranchMark, Checkpoint, ContextRequest};
use frank_types::ToolName;
use frank_types::now_iso8601;

pub const NAME: ToolName = ToolName::new("checkpoint");
pub const REWIND: ToolName = ToolName::new("rewind");
pub const NEW_CONTEXT: ToolName = ToolName::new("new_context");
pub const COMPACT: ToolName = ToolName::new("compact");

use crate::env::{Entry, Env};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry};

pub const ENTRY: Entry = ToolEntry {
    name: NAME,
    build,
    read_only: false,
    card: Card::NONE,
};

pub const REWIND_ENTRY: Entry = ToolEntry {
    name: REWIND,
    build: build_rewind,
    read_only: false,
    card: Card::NONE,
};

pub const NEW_CONTEXT_ENTRY: Entry = ToolEntry {
    name: NEW_CONTEXT,
    build: build_new_context,
    read_only: false,
    card: Card::NONE,
};

pub const COMPACT_ENTRY: Entry = ToolEntry {
    name: COMPACT,
    build: build_compact,
    read_only: false,
    card: Card::NONE,
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(session) = env.host.services.session.as_ref() else {
        return Ok(None);
    };
    Ok(Some(ToolDefinition {
        tool: Box::new(CheckpointTool::new(
            std::rc::Rc::clone(session),
            env.host.branch.clone(),
        )),
        prompt_snippet: Some(CHECKPOINT_SNIPPET),
    }))
}

fn build_rewind(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(RewindTool::new(env.host.branch.clone())),
        prompt_snippet: Some(REWIND_SNIPPET),
    }))
}

fn build_new_context(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(NewContextTool::new(env.host.branch.clone())),
        prompt_snippet: Some(NEW_CONTEXT_SNIPPET),
    }))
}

fn build_compact(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(CompactTool::new(env.host.branch.clone())),
        prompt_snippet: Some(COMPACT_SNIPPET),
    }))
}

pub const CHECKPOINT_SNIPPET: &str = "Mark the branch point the conversation can return to";
pub const REWIND_SNIPPET: &str = "Return to the marked branch point, keeping what you learned";
pub const NEW_CONTEXT_SNIPPET: &str = "Continue in a fresh context from a handoff summary";
pub const COMPACT_SNIPPET: &str = "Summarise the older turns of this conversation, then carry on";

/// Marks the branch point later `rewind` returns to.
pub struct CheckpointTool {
    definition: Tool,
    session: Rc<RefCell<SessionManager>>,
    mark: BranchMark,
}

impl CheckpointTool {
    pub fn new(session: Rc<RefCell<SessionManager>>, mark: BranchMark) -> Self {
        Self {
            definition: Tool {
                name: "checkpoint".into(),
                description: "Mark the current branch point of the conversation so a later rewind can collapse the exploration that follows into a short report.".into(),
                parameters: json!({"type":"object","properties":{"label":{"type":"string","description":"What the exploration that follows is for."}},"required":["label"],"additionalProperties":false}),
            },
            session,
            mark,
        }
    }
}

impl AgentTool for CheckpointTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                bail!("Cancelled");
            }
            let label = args
                .get("label")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .ok_or_else(|| anyhow!("label is required"))?;
            let parent = {
                let session = self.session.borrow();
                let leaf = session
                    .leaf_id()
                    .ok_or_else(|| anyhow!("The session has no branch point to mark yet."))?;
                match session.entry(leaf)?.as_deref() {
                    Some(SessionEntry::Message(entry))
                        if matches!(entry.message, Message::Assistant(_)) =>
                    {
                        entry.parent_id.clone()
                    }
                    _ => Some(leaf.to_owned()),
                }
            };
            let started_at = now_iso8601();
            self.mark.mark(Checkpoint {
                parent: parent.clone(),
                label: label.to_owned(),
                started_at: started_at.clone(),
            })?;
            Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: format!(
                        "Checkpoint: {label}\nFinish exploration and formulate findings."
                    ),
                })],
                details: Some(json!({
                    "label": label,
                    "startedAt": started_at,
                    "branchPoint": parent,
                })),
                is_error: false,
                terminate: false,
            })
        })
    }
}

/// Returns the conversation to the marked branch point, keeping a report of what was learned.
pub struct RewindTool {
    definition: Tool,
    mark: BranchMark,
}

impl RewindTool {
    pub fn new(mark: BranchMark) -> Self {
        Self {
            definition: Tool {
                name: "rewind".into(),
                description: "Return the conversation to the checkpoint you marked, dropping the exploration after it and keeping your report of what it learned. The turn continues from that report.".into(),
                parameters: json!({"type":"object","properties":{"report":{"type":"string","description":"What the exploration found: the facts, paths and decisions the next context needs."}},"required":["report"],"additionalProperties":false}),
            },
            mark,
        }
    }
}

impl AgentTool for RewindTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                bail!("Cancelled");
            }
            let report = args
                .get("report")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .unwrap_or_default();
            if report.is_empty() {
                bail!("Report cannot be empty.");
            }
            let checkpoint = self.mark.checkpoint().ok_or_else(|| {
                anyhow!("No active checkpoint. Create a checkpoint before calling rewind.")
            })?;
            self.mark.clear();
            self.mark.request(ContextRequest::Rewind {
                parent: checkpoint.parent,
                report: report.to_owned(),
            });
            Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: "Rewind requested.\nReport captured for context replacement.".into(),
                })],
                details: Some(json!({
                    "label": checkpoint.label,
                    "report": report,
                    "rewound": true,
                })),
                is_error: false,
                // The branch moves once the turn's tool traffic finishes, so the model stops calling
                // tools against a context that is about to be replaced.
                terminate: true,
            })
        })
    }
}

/// Asks for a compaction of the conversation before the next model request.
pub struct CompactTool {
    definition: Tool,
    mark: BranchMark,
}

impl CompactTool {
    pub fn new(mark: BranchMark) -> Self {
        Self {
            definition: Tool {
                name: "compact".into(),
                description: "Replace the older turns of this conversation with a summary and keep the recent ones, then carry on with the task. Call it when a phase is finished and its details are no longer needed, before you start a large new one. Do not call it in the middle of a phase: exact text in the older turns leaves your context.".into(),
                parameters: json!({"type":"object","properties":{"focus":{"type":"string","description":"What the summary must keep for the work ahead: decisions, paths, open problems. Leave it out for a general summary. An extractive summary opens with it."}},"additionalProperties":false}),
            },
            mark,
        }
    }
}

impl AgentTool for CompactTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                bail!("Cancelled");
            }
            let focus = args
                .get("focus")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|focus| !focus.is_empty())
                .map(str::to_owned);
            let details = json!({"requested": true, "focus": &focus});
            self.mark.request(ContextRequest::Compact { focus });
            Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: "Compaction requested. It runs before your next reply, then you carry on.".into(),
                })],
                details: Some(details),
                is_error: false,
                // The queued request stops the run before its next model request
                // (`BranchMark::compact_requested`), also when other calls share the batch.
                terminate: false,
            })
        })
    }
}

/// Continues in a fresh context carrying a handoff summary of the current one.
pub struct NewContextTool {
    definition: Tool,
    mark: BranchMark,
}

impl NewContextTool {
    pub fn new(mark: BranchMark) -> Self {
        Self {
            definition: Tool {
                name: "new_context".into(),
                description: "Continue in a fresh context window with a handoff summary written from the full history; the turn continues from it.".into(),
                parameters: json!({"type":"object","properties":{"focus":{"type":"string","description":"What the summary must keep: goal, decisions, paths, open questions. Omit for a general summary."}},"additionalProperties":false}),
            },
            mark,
        }
    }
}

impl AgentTool for NewContextTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                bail!("Cancelled");
            }
            let focus = args
                .get("focus")
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|focus| !focus.is_empty())
                .map(str::to_owned);
            self.mark.request(ContextRequest::NewContext { focus });
            Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: "New context window requested.".into(),
                })],
                details: Some(json!({"requested": true})),
                is_error: false,
                terminate: true,
            })
        })
    }
}
