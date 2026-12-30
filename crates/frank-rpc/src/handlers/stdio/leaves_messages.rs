use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::leaves_messages::LeavesMessages;
use crate::port::RpcChat;

/// Refused on an idle chat: reading the leaves needs the chat mutable, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} needs the chat mutable or writes the session, so it runs through idle_mut")
}

/// The messages on each leaf under `entry_id`.
pub(crate) fn idle_mut(
    chat: &mut impl RpcChat,
    LeavesMessages { entry_id }: LeavesMessages,
) -> Result<Option<Value>> {
    let leaves = chat.leaves_messages(&entry_id)?;
    Ok(Some(json!({"leavesMessages": leaves})))
}
