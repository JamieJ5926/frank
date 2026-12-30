//! The path a `bash` call takes when its `cwd` names a guest: the command runs on the other host
//! through one `ssh`, and the reply is built exactly as a local run's is.

use std::time::Instant;

use anyhow::Result;
use frank_machine::host::remote::GuestCall;
use frank_machine::host::{HostStop, SpawnCall};
use frank_tool_trait::types::AgentToolResult;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::BashTool;
use super::output::OutputBuffer;
use super::reply::{Stop, wall_time_since};

impl BashTool {
    /// Runs the command on a guest host. A transport failure is an error, never a local run: the
    /// guest's own exit status comes from the marker file its script wrote, so a command that
    /// really failed keeps its status and is not re-run.
    pub(crate) async fn run_remote(
        &self,
        call: GuestCall<'_>,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let started = Instant::now();
        let (chunks, mut received) = tokio::sync::mpsc::channel(8);
        let mut buffer =
            OutputBuffer::new(self.limits, self.config.clone(), self.scratch_dir.clone());
        let spawn = call.guest.spawn(SpawnCall {
            command: call.command,
            cwd: call.cwd,
            env: call.env,
            cancel,
            timeout: call.timeout,
            grace_ms: self.jobs.config().kill_grace_ms,
            chunks: Some(chunks),
            chunk_bytes: self.config.read_chunk_bytes,
            excerpt_bytes: self.config.result_tail_bytes,
        });
        // The output spills while the command runs: the channel is drained as `spawn` sends.
        let drain = async {
            while let Some(chunk) = received.recv().await {
                buffer.append(&chunk).await?;
            }
            anyhow::Ok(())
        };
        let (output, ()) = tokio::try_join!(spawn, drain)?;
        let collected = buffer.finish().await?;
        let stop = match output.stop {
            HostStop::None => None,
            HostStop::Aborted => Some(Stop::Aborted),
            HostStop::TimedOut => Some(Stop::TimedOut),
            HostStop::CutAtDeadline => Some(Stop::CutAtDeadline),
        };
        let mut result = self.settle(
            collected,
            stop,
            call.command,
            call.timeout,
            output.status,
            wall_time_since(started),
            call.suppress,
            false,
            false,
        )?;
        if let Some(details) = result.details.as_mut() {
            details["remote"] = json!({
                "destination": call.guest.describe(),
                "path": call.cwd.display().to_string(),
                "attempts": 1,
                "lease": output.lease,
            });
        }
        Ok(result)
    }
}
