use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::job_summaries::JobSummaries;
use crate::port::RpcChat;

/// The session's background jobs and how many are running.
pub(crate) fn idle(chat: &impl RpcChat, _: JobSummaries) -> Result<Option<Value>> {
    Ok(Some(
        json!({"jobs": chat.job_summaries(), "running": chat.running_jobs()}),
    ))
}
