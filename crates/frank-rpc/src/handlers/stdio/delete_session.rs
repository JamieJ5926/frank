use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::delete_session::DeleteSession;
use crate::port::RpcChat;
use crate::session::print_warnings;

/// Refused on an idle chat: deleting replaces the chat, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} replaces the chat, so it runs through idle_mut")
}

/// Deletes the session and reports whether it was removed.
pub(crate) async fn idle_mut(chat: &mut impl RpcChat, _: DeleteSession) -> Result<Option<Value>> {
    let removed = chat.delete_session().await?;
    print_warnings(chat);
    Ok(Some(json!({"removed": removed})))
}
