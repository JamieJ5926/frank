//! The `wait` tool: a top-level way for a model to block on one background job (`jobId`) or for a
//! number of seconds (`seconds`). Both modes share the jobs registry's wait logic in
//! `tools::jobs`. A queued steering message, or an earlier call of the reply that did not run, ends
//! either one.

use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, Tool, ToolName};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::host::LaneHost;
use crate::msg::Hub;
use crate::tools::task::Subagents;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::lane_watcher::LaneWatcher;
use frank_tools::env::MailWatcher;
use frank_tools::jobs::{Jobs, JobsConfig, WaitWake, pause_for, wait_for_job};
use tokio::sync::watch;

pub const NAME: ToolName = ToolName::new("wait");

pub fn entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: true,
        card: Card::NONE,
    }
}

fn build<C, H: LaneHost>(env: &ToolEnv<'_, C, H>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(WaitTool::new(
            env.host.services.jobs().clone(),
            env.host.services.subagents(),
            env.host
                .services
                .msg()
                .map(|mount| (mount.hub.clone(), mount.agent.clone())),
        )),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

const PROMPT_SNIPPET: &str = "Block for work the current turn needs; a job that finishes wakes the lane by itself";

const DESCRIPTION: &str = "Only when blocked with nothing else to do: wait for a background job (jobId) or for seconds. Returns at once if the job is done; a queued message ends the wait. If your seat offers `yield` and your only outstanding work is your own background job, end the turn: the daemon holds the lane up to `lanes.yieldJobWaitSecs` and resumes it with the completion notice. Partial output: `jobs` `output`.";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WaitArgs {
    job_id: Option<String>,
    seconds: Option<f64>,
}

pub struct WaitTool {
    definition: Tool,
    jobs: Arc<Jobs>,
    /// This session's children, whose settled results end a wait. `None` where the build runs no child.
    subagents: Option<Rc<Subagents>>,
    /// This agent's hub and name, whose mail ends a wait. `None` where no hub is mounted.
    mail: Option<(Arc<Hub>, String)>,
}

impl WaitTool {
    pub fn new(
        jobs: Arc<Jobs>,
        subagents: Option<Rc<Subagents>>,
        mail: Option<(Arc<Hub>, String)>,
    ) -> Self {
        Self {
            definition: definition(&jobs.config()),
            jobs,
            subagents,
            mail,
        }
    }

    /// This agent's mail as the wait watches it.
    fn mail_watcher(&self) -> Option<Rc<dyn MailWatcher>> {
        self.mail
            .clone()
            .map(|(hub, agent)| Rc::new(WaitMail { hub, agent }) as Rc<dyn MailWatcher>)
    }

    /// This agent's child lanes as the waits watch them.
    fn lanes(&self) -> Option<Rc<dyn LaneWatcher>> {
        self.subagents.clone().map(|lanes| lanes as _)
    }

    /// Subscribes to what ends a duration wait, at the call's start.
    fn wake(&self) -> WaitWake {
        WaitWake::new(self.jobs.clone(), self.lanes(), self.mail_watcher())
    }

    /// Subscribes to what ends a wait on one job, at the call's start.
    fn wake_for_job(&self) -> WaitWake {
        WaitWake::for_job(self.jobs.clone(), self.lanes(), self.mail_watcher())
    }

    async fn run(&self, args: &JsonObject, signals: CallSignals<'_>) -> Result<AgentToolResult> {
        let args: WaitArgs = serde_json::from_value(Value::Object(args.clone()))
            .context("invalid wait arguments")?;
        match (args.job_id, args.seconds) {
            (Some(id), seconds) => {
                wait_for_job(
                    &self.jobs,
                    Some(id),
                    seconds,
                    None,
                    signals,
                    &mut self.wake_for_job(),
                )
                .await
            }
            (None, Some(seconds)) => {
                pause_for(&self.jobs, seconds, signals, &mut self.wake()).await
            }
            (None, None) => bail!("wait needs a jobId or seconds"),
        }
    }
}

impl AgentTool for WaitTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    /// A wait always blocks, so a message queued mid-call ends it.
    fn interruptible(&self, _arguments: &JsonObject) -> bool {
        true
    }

    /// A caller with no steering channel, such as a hook, gets a signal that never fires.
    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            let never = CancellationToken::new();
            let no_note = OnceLock::new();
            let signals = CallSignals {
                cancel,
                steer: &never,
                steer_note: &no_note,
            };
            self.run(args, signals).await
        })
    }

    fn execute_with<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(args, signals))
    }
}

/// This agent's mail: its hub, and the id the hub keys its inbox by. A hub holds every agent's
/// mail, so the agent is named here.
pub struct WaitMail {
    pub hub: Arc<Hub>,
    pub agent: String,
}

impl MailWatcher for WaitMail {
    fn pending(&self) -> bool {
        self.hub
            .addressed_unpointed(&self.agent)
            .is_ok_and(|envelopes| !envelopes.is_empty())
    }

    fn arrivals(&self) -> watch::Receiver<u64> {
        self.hub.arrivals()
    }
}

/// The tool definition. The duration defaults are read from the same config the waits use, so the
/// schema cannot drift from the behavior.
fn definition(config: &JobsConfig) -> Tool {
    Tool {
        name: NAME.as_str().to_owned(),
        description: DESCRIPTION.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "jobId": {
                    "type": "string",
                    "description": "The jobs tool's jobId",
                },
                "seconds": {
                    "type": "number",
                    "description": format!(
                        "Seconds to block; with jobId, the most to wait (default {}, cap {})",
                        config.wait_default_secs, config.wait_max_secs
                    ),
                },
            },
            "additionalProperties": false,
        }),
    }
}

