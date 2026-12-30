use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::commands::stdio::navigate_summarized::NavigateSummarized;
use crate::port::RpcChat;
use crate::session::{navigated, tree_text};

/// Refused on an idle chat: navigating needs the chat mutable, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} needs the chat mutable or writes the session, so it runs through idle_mut")
}

/// Moves to `entry_id`, summarising the branch left behind, and reports where the editor should land,
/// with any warnings the move raised. A failed move leaves them queued.
pub(crate) async fn idle_mut(
    chat: &mut impl RpcChat,
    NavigateSummarized {
        entry_id,
        instructions,
    }: NavigateSummarized,
    cancel: &CancellationToken,
) -> Result<Option<Value>> {
    let moved = chat
        .navigate_summarized(&entry_id, instructions.as_deref(), cancel)
        .await
        .map_err(|error| anyhow!("{}", tree_text(error)))?;
    let mut data = navigated(&moved);
    let warnings = chat.take_warnings();
    if !warnings.is_empty() {
        data["warnings"] = json!(warnings);
    }
    Ok(Some(data))
}
