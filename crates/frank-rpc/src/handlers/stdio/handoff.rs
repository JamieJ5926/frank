use anyhow::{Result, anyhow};
use serde_json::{Value, to_value};
use tokio_util::sync::CancellationToken;

use crate::commands::stdio::handoff::Handoff;
use crate::port::RpcChat;
use crate::session::compact_text;

/// Hands the chat off and reports the note's path and token count and the tokens it held before.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    Handoff {
        custom_instructions,
    }: Handoff,
    cancel: &CancellationToken,
) -> Result<Option<Value>> {
    let outcome = chat
        .handoff(custom_instructions.as_deref(), cancel)
        .await
        .map_err(|error| anyhow!(compact_text(error)))?;
    Ok(Some(to_value(outcome)?))
}
