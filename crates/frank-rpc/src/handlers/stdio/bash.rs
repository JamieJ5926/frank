use anyhow::Result;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::commands::stdio::bash::Bash;
use crate::port::RpcChat;

/// Runs a bash command the way the daemon does, with its output chunks dropped: the reply is the
/// run's record, and the chat writes the `bash_execution` entry. The stop token ends the run, so a stop signal
/// reaches a long stdio command. The daemon's bash branch does not take a stop token (docs/rpc.md).
pub(crate) async fn idle(
    chat: &impl RpcChat,
    Bash {
        command,
        exclude_from_context,
    }: Bash,
    cancel: &CancellationToken,
) -> Result<Option<Value>> {
    Ok(Some(
        chat.run_bash(&command, exclude_from_context.unwrap_or(false), cancel)
            .await?,
    ))
}
