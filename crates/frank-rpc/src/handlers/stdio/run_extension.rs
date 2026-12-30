use anyhow::Result;
use serde_json::{Value, to_value};
use tokio_util::sync::CancellationToken;

use crate::commands::stdio::run_extension::RunExtension;
use crate::port::RpcChat;

/// Runs a named extension command and reports its reply.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    RunExtension { name, args }: RunExtension,
    cancel: &CancellationToken,
) -> Result<Option<Value>> {
    let reply = chat.run_extension_command(&name, &args, cancel).await?;
    Ok(Some(to_value(reply)?))
}
