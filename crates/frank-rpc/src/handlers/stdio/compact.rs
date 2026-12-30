use anyhow::{Result, anyhow};
use serde_json::{Value, to_value};
use tokio_util::sync::CancellationToken;

use crate::commands::stdio::compact::Compact;
use crate::port::RpcChat;
use crate::session::compact_text;

/// Compacts the chat and reports pi's `CompactionResult`.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    Compact {
        custom_instructions,
    }: Compact,
    cancel: &CancellationToken,
) -> Result<Option<Value>> {
    let outcome = chat
        .compact(custom_instructions.as_deref(), cancel)
        .await
        .map_err(|error| anyhow!(compact_text(error)))?;
    Ok(Some(to_value(outcome)?))
}
