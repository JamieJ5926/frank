use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::navigate::Navigate;
use crate::port::RpcChat;
use crate::session::navigated;

/// Refused on an idle chat: navigating needs the chat mutable, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} needs the chat mutable or writes the session, so it runs through idle_mut")
}

/// Moves to `entry_id` and reports where the editor should land, with any warnings the move raised.
/// A failed move leaves them queued.
pub(crate) async fn idle_mut(
    chat: &mut impl RpcChat,
    Navigate { entry_id }: Navigate,
) -> Result<Option<Value>> {
    let moved = chat.navigate(&entry_id).await?;
    let mut data = navigated(&moved);
    let warnings = chat.take_warnings();
    if !warnings.is_empty() {
        data["warnings"] = json!(warnings);
    }
    Ok(Some(data))
}
