use std::rc::Rc;

use anyhow::{Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::tools::task::{Subagents, TaskTool};
use frank_lanes::children::{ChildMessenger, Phase};
use frank_types::ToolName;

pub const SPAWN: ToolName = ToolName::new("vibe_spawn");
pub const SEND: ToolName = ToolName::new("vibe_send");
pub const WAIT: ToolName = ToolName::new("vibe_wait");
pub const KILL: ToolName = ToolName::new("vibe_kill");
pub const LIST: ToolName = ToolName::new("vibe_list");

use crate::host::LaneHost;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};

pub fn spawn_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: SPAWN,
        build: |env: &ToolEnv<'_, C, H>| build(SPAWN, Operation::Spawn, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn send_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: SEND,
        build: |env: &ToolEnv<'_, C, H>| build(SEND, Operation::Send, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn wait_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: WAIT,
        build: |env: &ToolEnv<'_, C, H>| build(WAIT, Operation::Wait, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn kill_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: KILL,
        build: |env: &ToolEnv<'_, C, H>| build(KILL, Operation::Kill, env),
        read_only: false,
        card: Card::NONE,
    }
}

pub fn list_entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: LIST,
        build: |env: &ToolEnv<'_, C, H>| build(LIST, Operation::List, env),
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C, H: LaneHost>(
    name: frank_types::ToolName,
    operation: Operation,
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(subagents) = env.host.services.subagents() else {
        anyhow::bail!("{} needs subagents", name.as_str());
    };
    Ok(Some(ToolDefinition {
        tool: Box::new(VibeTool::new(
            operation,
            subagents.clone(),
            env.host.services.msg().map(|mount| mount.hub.clone()),
        )),
        prompt_snippet: Some("Direct background workers"),
    }))
}

const DESCRIPTION: &str = "Control background vibe workers. Spawn workers with vibe_spawn, direct them with vibe_send, wait for results, cancel them, or list the roster.";

#[derive(Clone, Copy)]
pub enum Operation {
    Spawn,
    Send,
    Wait,
    Kill,
    List,
}

pub struct VibeTool {
    definition: Tool,
    operation: Operation,
    subagents: Rc<Subagents>,
    task: TaskTool,
}

impl VibeTool {
    pub fn new(
        operation: Operation,
        subagents: Rc<Subagents>,
        hub: Option<std::sync::Arc<crate::msg::Hub>>,
    ) -> Self {
        let name = match operation {
            Operation::Spawn => SPAWN,
            Operation::Send => SEND,
            Operation::Wait => WAIT,
            Operation::Kill => KILL,
            Operation::List => LIST,
        };
        Self {
            definition: Tool {
                name: name.as_str().to_owned(),
                description: DESCRIPTION.to_owned(),
                parameters: parameters(operation),
            },
            operation,
            task: TaskTool::new(0, Rc::clone(&subagents), hub).without_brief_check(),
            subagents,
        }
    }

    async fn run(&self, args: &JsonObject, cancel: &CancellationToken) -> Result<AgentToolResult> {
        match self.operation {
            Operation::Spawn => self.spawn(args, cancel).await,
            Operation::Send => self.send(args).await,
            Operation::Wait => self.wait(args, cancel).await,
            Operation::Kill => self.kill(args),
            Operation::List => self.list(),
        }
    }

    async fn spawn(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let params: SpawnParams =
            serde_json::from_value(serde_json::Value::Object(args.clone()))
                .map_err(|error| anyhow!("Invalid vibe_spawn arguments: {error}"))?;
        if params.prompt.trim().is_empty() {
            bail!("vibe_spawn prompt must not be empty");
        }
        let host = self.subagents.source.current();
        let agent = tier_seat(
            &params.cli,
            &host.seats().seats,
            &host.settings().model_roles,
        )?;
        let mut task_args = JsonObject::new();
        // The vibe director has no merge tool, so its helpers edit its own checkout, not a lane branch.
        task_args.insert(
            "tasks".to_owned(),
            json!([{"agent": agent, "name": params.name, "task": params.prompt, "repo": params.repo, "shared": true}]),
        );
        let result = self
            .task
            .execute("vibe_spawn", &task_args, cancel, &|_| {})
            .await?;
        Ok(result)
    }

    async fn send(&self, args: &JsonObject) -> Result<AgentToolResult> {
        let params: SendParams = serde_json::from_value(serde_json::Value::Object(args.clone()))
            .map_err(|error| anyhow!("Invalid vibe_send arguments: {error}"))?;
        let message = params.message.trim();
        if message.is_empty() {
            bail!("vibe_send message must not be empty");
        }
        let write_mark = self.subagents.lane_spawner().map_or(0, |spawner| spawner.write_mark());
        self.subagents
            .message_child(None, &params.session, message)
            .await?;
        if let Some(spawner) = self.subagents.lane_spawner() {
            let lanes: Vec<String> = self.subagents.children.row(&params.session).and_then(|row| row.lane).into_iter().collect();
            spawner.persisted(write_mark, &lanes).await.map_err(anyhow::Error::msg)?;
        }
        Ok(text(json!({"session": params.session, "queued": true})))
    }

    async fn wait(&self, args: &JsonObject, cancel: &CancellationToken) -> Result<AgentToolResult> {
        let params: WaitParams = serde_json::from_value(serde_json::Value::Object(args.clone()))
            .map_err(|error| anyhow!("Invalid vibe_wait arguments: {error}"))?;
        let ids = params.sessions.unwrap_or_default();
        let mut watch = self.subagents.children.settled_watch();
        loop {
            if cancel.is_cancelled() {
                bail!("vibe_wait cancelled");
            }
            let selected = if ids.is_empty() {
                self.subagents
                    .children
                    .snapshot()
                    .into_iter()
                    .filter_map(|row| match row.phase {
                        Phase::Settled(_) => Some(row.id.to_string()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            } else {
                ids.clone()
            };
            if !selected.is_empty()
                && let Some(results) = self.subagents.claim_selected(None, &selected)?
            {
                return Ok(AgentToolResult {
                    content: vec![UserContent::Text(TextContent {
                        text: serde_json::to_string(&results)?,
                    })],
                    details: Some(json!({"results": results})),
                    is_error: false,
                    terminate: false,
                });
            }
            tokio::select! {
                () = cancel.cancelled() => bail!("vibe_wait cancelled"),
                changed = watch.changed() => if changed.is_err() { bail!("child registry closed"); },
            }
        }
    }

    fn kill(&self, args: &JsonObject) -> Result<AgentToolResult> {
        let params: SessionParams = serde_json::from_value(serde_json::Value::Object(args.clone()))
            .map_err(|error| anyhow!("Invalid vibe_kill arguments: {error}"))?;
        let running = self.subagents.children.cancel(None, &params.session)?;
        Ok(text(
            json!({"session": params.session, "cancelled": running}),
        ))
    }

    fn list(&self) -> Result<AgentToolResult> {
        let rows = self.subagents.children.snapshot();
        let rows = rows.into_iter().map(|row| json!({
            "id": row.id,
            "seat": row.seat,
            "model": row.model,
            "state": match row.phase { Phase::Spawned => "spawned", Phase::Running => "running", Phase::Settled(_) => "settled", Phase::Delivered(_) => "delivered" },
        })).collect::<Vec<_>>();
        Ok(text(json!({"sessions": rows})))
    }
}

fn text(value: serde_json::Value) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent {
            text: value.to_string(),
        })],
        details: Some(value),
        is_error: false,
        terminate: false,
    }
}

fn parameters(operation: Operation) -> serde_json::Value {
    match operation {
        Operation::Spawn => {
            json!({"type":"object","properties":{"cli":{"type":"string","enum":["fast","good"],"description":"fast runs the sonic seat, good runs the task seat."},"prompt":{"type":"string","description":"The task the worker runs, in full."},"name":{"type":["string","null"],"description":"Optional name for the worker."},"repo":{"type":"string","description":"The repository the worker's work goes to; required."}},"required":["cli","prompt","repo"],"additionalProperties":false})
        }
        Operation::Send => {
            json!({"type":"object","properties":{"session":{"type":"string","description":"The worker session id, as vibe_list reports it."},"message":{"type":"string","description":"The message to queue for the worker; must not be empty."}},"required":["session","message"],"additionalProperties":false})
        }
        Operation::Wait => {
            json!({"type":"object","properties":{"sessions":{"type":"array","items":{"type":"string"},"description":"Session ids to wait for; omit to take any settled worker."}},"additionalProperties":false})
        }
        Operation::Kill => {
            json!({"type":"object","properties":{"session":{"type":"string","description":"The worker session id to cancel, as vibe_list reports it."}},"required":["session"],"additionalProperties":false})
        }
        Operation::List => json!({"type":"object","properties":{},"additionalProperties":false}),
    }
}

/// The seat each worker flavor runs, after the reference implementation's `VIBE_CLI_AGENT` (`vibe/runtime.ts:68-71`). `fast`
/// is the `sonic` seat, whose `model` is the `@smol` role. `good` is the `task` seat, which names no
/// model and so runs what any `task` child runs.
const FAST_SEAT: &str = "sonic";
const GOOD_SEAT: &str = "task";

/// The seat a worker flavor runs. A seat whose `model` entries are all `@role` names with no
/// `modelRoles` row would fall back to that same model and make the flavor a no-op, so that
/// is an error naming the missing row.
fn tier_seat<'a>(
    cli: &str,
    seats: &'a [frank_loader::Seat],
    model_roles: &std::collections::BTreeMap<String, String>,
) -> Result<&'a str> {
    let name = match cli {
        "fast" => FAST_SEAT,
        "good" => GOOD_SEAT,
        other => bail!("vibe_spawn cli must be fast or good, got {other}"),
    };
    let seat = seats
        .iter()
        .find(|seat| seat.name == name)
        .ok_or_else(|| {
            anyhow!(
                "vibe_spawn cli {cli} runs seat {name}, which is not loaded; {}",
                frank_loader::seed::INIT_HINT
            )
        })?;
    let unresolved = seat
        .models
        .iter()
        .all(|row| frank_loader::models::expand_alias(row, model_roles).is_none());
    if let Some(row) = seat.models.first().filter(|_| unresolved) {
        let role = row.trim().trim_start_matches('@');
        bail!(
            "vibe_spawn cli {cli} runs seat {name} on model {row}, but settings have no modelRoles.{role} row; add `{role} = \"<provider/model>\"` under [modelRoles]"
        );
    }
    Ok(&seat.name)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SpawnParams {
    cli: String,
    prompt: String,
    name: Option<String>,
    repo: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendParams {
    session: String,
    message: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionParams {
    session: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitParams {
    sessions: Option<Vec<String>>,
}

impl AgentTool for VibeTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }
    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(args, cancel))
    }
}
