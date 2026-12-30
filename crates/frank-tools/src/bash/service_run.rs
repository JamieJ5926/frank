//! A `bash` call's named-service path: the command starts as a supervised service and the call
//! returns once the service's readiness conditions pass.

use std::time::{Duration, Instant};

use anyhow::Result;
use frank_tool_trait::types::AgentToolResult;
use frank_types::{TextContent, UserContent};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::invoke::ShellCall;
use super::reply::wall_time_since;
use super::{BashTool, service};
use crate::jobs::{JobRequest, ServiceMode};

impl BashTool {
    /// Starts the command as a named service and waits for its readiness conditions. The service
    /// outlives the call, so the reply names the `proc://` reads and writes that reach it. A live
    /// name is stopped and replaced by the new spec.
    pub(super) async fn run_service(
        &self,
        call: &ShellCall<'_>,
        name: &str,
        ready: Option<service::ReadySpec>,
        started: Instant,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        self.jobs.replace_service(name).await?;
        // After the replace, so a restart may take over the port its old process held.
        if let Some(ready) = &ready {
            let budget = Duration::from_millis(self.jobs.config().poll_interval_ms);
            ready.require_free_port(budget).await?;
        }
        let request = JobRequest {
            command: call.command.to_owned(),
            raw_command: call.raw_command.to_owned(),
            shell: call.shell.to_path_buf(),
            shell_flag: self.config.shell_flag.clone(),
            cwd: call.cwd.to_path_buf(),
            env: call.env.to_vec(),
            unset: call.unset.to_vec(),
            timeout: None,
            handover_on_timeout: false,
            stdin: true,
            proc_headroom: self.jobs.config().proc_headroom,
            tool_nice: self.jobs.config().tool_nice,
            read_chunk_bytes: self.config.read_chunk_bytes,
            sandbox: call.sandbox.clone(),
            settle: None,
            uncounted: false,
            pty: None,
            suppress: call.suppress,
        };
        self.jobs
            .start_service_cancellable(name, request, ServiceMode::Session, cancel)
            .await?;
        let Some(ready) = ready else {
            return Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: format!(
                        "Started service \"{name}\": {}\n{}",
                        call.command,
                        service_usage(name)
                    ),
                })],
                details: Some(json!({ "service": name, "running": true })),
                is_error: false,
                terminate: false,
            });
        };
        let readiness = match service::wait(
            &self.jobs,
            name,
            &ready,
            self.config.read_chunk_bytes,
            cancel,
        )
        .await
        {
            Ok(readiness) => readiness,
            Err(error) => {
                self.jobs.kill_and_settle(name).await.ok();
                return Err(error);
            }
        };
        let state = match readiness {
            service::Readiness::Ready => "ready",
            service::Readiness::Exited(_) => "exited",
            service::Readiness::TimedOut => "notReady",
        };
        let mut details = json!({
            "service": name,
            "state": state,
            "wallTimeSeconds": wall_time_since(started),
        });
        let (mut text, is_error) = match readiness {
            service::Readiness::Ready => (
                format!(
                    "Service \"{name}\" is ready after {}s: {}\n{}",
                    wall_time_since(started),
                    call.command,
                    service_usage(name)
                ),
                false,
            ),
            service::Readiness::Exited(code) => {
                details["exitCode"] = json!(code);
                (
                    format!(
                        "Service \"{name}\" exited with code {code} before it was ready: {}",
                        call.command
                    ),
                    code != 0,
                )
            }
            service::Readiness::TimedOut => (
                format!(
                    "Service \"{name}\" did not become ready ({}); it is still running: {}",
                    ready.describe(&self.config),
                    call.command
                ),
                true,
            ),
        };
        let output = self.job_output(name).await?;
        let log = self.render(output, "");
        if !log.is_empty() {
            text.push_str("\n\n");
            text.push_str(&log);
        }
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: Some(details),
            is_error,
            terminate: false,
        })
    }
}

/// What a service start says about reaching the service afterwards.
fn service_usage(name: &str) -> String {
    format!(
        "read proc://{name} shows its log; write proc://{name} sends stdin; \
         write proc://{name}/kill stops it; write proc://{name}/mode takes persist or session."
    )
}
