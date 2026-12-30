//! The four board tools a session and its lanes share: `board_list`, `board_add`, `board_claim`
//! and `board_update`. Each acts on the board of the parent session it was built for, and names
//! the lane it answers to as the claimant.
//!
//! Source: deepseek-harness 687f282e `packages/experimental/tool-agent-team/src/index.ts` (the
//! list/get/claim/complete flow the lead and its teammates share). The task shape, the
//! compare-and-set and the claim rules live in [`frank_lanes::board`].

use std::future::ready;

use anyhow::Result;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use frank_lanes::board::{self, Call, UpdateAction, View};
use frank_types::ToolName;

pub const LIST: ToolName = ToolName::new("board_list");
pub const ADD: ToolName = ToolName::new("board_add");
pub const CLAIM: ToolName = ToolName::new("board_claim");
pub const UPDATE: ToolName = ToolName::new("board_update");

use crate::host::LaneHost;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};

pub fn list_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: LIST,
        build: |env: &ToolEnv<'_, C, H>| build_board(Kind::List, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn add_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: ADD,
        build: |env: &ToolEnv<'_, C, H>| build_board(Kind::Add, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn claim_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: CLAIM,
        build: |env: &ToolEnv<'_, C, H>| build_board(Kind::Claim, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn update_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: UPDATE,
        build: |env: &ToolEnv<'_, C, H>| build_board(Kind::Update, env),
        read_only: false,
        card: Card::NONE,
    }
}

fn build_board<C, H: LaneHost>(
    kind: Kind,
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(mount) = env.host.services.board() else {
        return Ok(None);
    };
    let snippet = match kind {
        Kind::List => LIST_SNIPPET,
        Kind::Add => ADD_SNIPPET,
        Kind::Claim => CLAIM_SNIPPET,
        Kind::Update => UPDATE_SNIPPET,
    };
    Ok(Some(ToolDefinition {
        tool: Box::new(BoardTool::new(kind, mount.clone())),
        prompt_snippet: Some(snippet),
    }))
}

pub const LIST_SNIPPET: &str = "List the shared task board of this session and its lanes";
pub const ADD_SNIPPET: &str =
    "Add a task to the shared board with its dependencies and write scope";
pub const CLAIM_SNIPPET: &str = "Claim a ready board task for this lane";
pub const UPDATE_SNIPPET: &str = "Change a board task you claimed, comparing its revision";

/// Which of the four tools a [`BoardTool`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    List,
    Add,
    Claim,
    Update,
}

impl Kind {
    fn name(self) -> ToolName {
        match self {
            Self::List => LIST,
            Self::Add => ADD,
            Self::Claim => CLAIM,
            Self::Update => UPDATE,
        }
    }
}

pub struct BoardTool {
    kind: Kind,
    mount: board::Mount,
    definition: Tool,
}

impl BoardTool {
    pub fn new(kind: Kind, mount: board::Mount) -> Self {
        Self {
            kind,
            mount,
            definition: definition(kind),
        }
    }

    fn run(&self, args: &JsonObject) -> Result<AgentToolResult> {
        let value = serde_json::Value::Object(args.clone());
        let call = match self.kind {
            Kind::List => Call::List,
            Kind::Add => serde_json::from_value::<AddCall>(value)?.call(),
            Kind::Claim => serde_json::from_value::<ClaimCall>(value)?.call(),
            Kind::Update => serde_json::from_value::<UpdateCall>(value)?.call()?,
        };
        let changed = self.mount.call(call.clone()).map(|views| match &call {
            Call::List => list(&views),
            Call::Add { .. } => views
                .last()
                .map(render)
                .unwrap_or_else(|| "The board holds no tasks.".to_owned()),
            Call::Claim { id, .. } | Call::Update { id, .. } => views
                .iter()
                .find(|view| view.task.id == *id)
                .map(render)
                .unwrap_or_else(|| format!("the board no longer holds {id}")),
        });
        Ok(match changed {
            Ok(text) => text_result(text, false),
            Err(error) => text_result(format!("error: {error}"), true),
        })
    }
}

#[derive(Deserialize)]
struct AddCall {
    title: String,
    #[serde(default)]
    deps: Vec<String>,
    #[serde(default)]
    write_scope: Vec<String>,
}

impl AddCall {
    fn call(self) -> Call {
        Call::Add {
            title: self.title,
            deps: self.deps,
            write_scope: self.write_scope,
        }
    }
}

#[derive(Deserialize)]
struct ClaimCall {
    id: String,
    #[serde(default)]
    revision: Option<u64>,
}

impl ClaimCall {
    fn call(self) -> Call {
        Call::Claim {
            id: self.id,
            revision: self.revision,
        }
    }
}

#[derive(Deserialize)]
struct UpdateCall {
    id: String,
    revision: u64,
    #[serde(default)]
    action: Option<UpdateAction>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    write_scope: Option<Vec<String>>,
    #[serde(default)]
    deps: Option<Vec<String>>,
}

impl UpdateCall {
    fn call(self) -> Result<Call> {
        let action = match (self.action, self.status.as_deref()) {
            (Some(_), Some(_)) => anyhow::bail!(
                "board_update names both action and status; pass exactly one of them"
            ),
            (Some(action), None) => action,
            (None, Some("done")) => UpdateAction::Complete,
            (None, Some(status)) => anyhow::bail!(
                "board_update status {status:?} has no single action; use action release, complete, reopen, edit, set_deps or drop"
            ),
            (None, None) => anyhow::bail!(
                "board_update needs an action (release, complete, reopen, edit, set_deps or drop); status \"done\" means action \"complete\""
            ),
        };
        Ok(Call::Update {
            id: self.id,
            revision: self.revision,
            action,
            title: self.title,
            write_scope: self.write_scope,
            deps: self.deps,
        })
    }
}

/// Every task as one line each, or a line saying the board is empty.
fn list(views: &[View]) -> String {
    if views.is_empty() {
        return "The board holds no tasks.".to_owned();
    }
    views.iter().map(render).collect::<Vec<_>>().join("\n")
}

/// One task as a line: its identity, state, revision, readiness, claimant, scope and
/// dependencies, then its title.
fn render(view: &View) -> String {
    let task = &view.task;
    let claimant = task.claimant.as_deref().unwrap_or("-");
    let scope = join_or_dash(&task.write_scope);
    let deps = join_or_dash(&task.deps);
    format!(
        "{} {} rev={} ready={} claimant={claimant} scope={scope} deps={deps} | {}",
        task.id,
        task.status.as_str(),
        task.revision,
        if view.ready { "yes" } else { "no" },
        task.title
    )
}

fn join_or_dash(values: &[String]) -> String {
    if values.is_empty() {
        "-".to_owned()
    } else {
        values.join(",")
    }
}

fn text_result(text: String, is_error: bool) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details: None,
        is_error,
        terminate: false,
    }
}

impl AgentTool for BoardTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _arguments: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(ready(self.run(args)))
    }
}

fn definition(kind: Kind) -> Tool {
    let (description, parameters) = match kind {
        Kind::List => (
            "List every task on the shared board of this session and its lanes, in creation order. A line reads `<id> <status> rev=<n> ready=<yes|no> claimant=<lane|-> scope=<paths|-> deps=<ids|-> | <title>`. The status word is `pending`, `claimed`, `done` or `dropped`; `rev=<n>` is the task's `revision`, which board_claim and board_update compare, so read it here first. To finish a claimed task (status `done`), call board_update with action `complete`. `ready` means the task is pending and every dependency is done.".to_owned(),
            json!({"type": "object", "properties": {}}),
        ),
        Kind::Add => (
            "Add a task to the shared board as `pending` at revision 1, with the parent session as its author. `deps` names tasks that must be done before another lane may claim it. `write_scope` is path prefixes, relative to the chat's workspace or absolute for a file in another repository; `..`, `.` and empty segments are refused, and a second lane claiming an overlapping task is refused. The reply is the new task's line.".to_owned(),
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "What the task is, in one line."},
                    "deps": {"type": "array", "items": {"type": "string"}, "description": "Task ids that must be done first."},
                    "write_scope": {"type": "array", "items": {"type": "string"}, "description": "Path prefixes this task writes, relative to the chat's workspace or absolute for a file in another repository."},
                },
                "required": ["title"],
            }),
        ),
        Kind::Claim => (
            "Claim `id` for this lane. Pass `revision` from board_list; when `revision` is omitted the claim uses the revision the task holds now, so a task unclaimed at the time of the call is claimed at its current revision. A named revision that is stale is still refused, as is a claim when the task is not pending, when a dependency is not done, or when another claimed task writes an overlapping path. The reply is the task's line at its new revision.".to_owned(),
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "The task to claim."},
                    "revision": {"type": "integer", "minimum": 1, "description": "The revision board_list shows for it; omit it to claim at the current revision."},
                },
                "required": ["id"],
            }),
        ),
        Kind::Update => (
            "Change `id` at `revision`, which must match the current revision or the call is refused. Give exactly one of `action` or `status`. `release` returns a claimed task to pending, `complete` finishes a claimed task and sets its status to `done` (`status` `done` is accepted in place of `action`: both name `complete`), `reopen` returns a done task to pending, `edit` changes the title or write scope, `set_deps` replaces the dependency list, and `drop` tombstones a task no other task depends on. Only the claimant or the parent session may change a task.".to_owned(),
            json!({
                "type": "object",
                "properties": {
                    "id": {"type": "string", "description": "The task to change."},
                    "revision": {"type": "integer", "minimum": 1, "description": "The revision board_list shows for it."},
                    "action": {"type": "string", "enum": ["release", "complete", "reopen", "edit", "set_deps", "drop"], "description": "Which change to make; each action is described above. `complete` sets status `done`."},
                    "status": {"type": "string", "enum": ["done"], "description": "Alias for action `complete`; send status `done` instead of `action`, not with it."},
                    "title": {"type": "string", "description": "edit: the new one-line title."},
                    "write_scope": {"type": "array", "items": {"type": "string"}, "description": "edit: the new path prefixes."},
                    "deps": {"type": "array", "items": {"type": "string"}, "description": "set_deps: the whole replacement list."},
                },
                "required": ["id", "revision"],
                "anyOf": [{"required": ["action"]}, {"required": ["status"]}],
            }),
        ),
    };
    Tool {
        name: kind.name().as_str().to_owned(),
        description,
        parameters,
    }
}
