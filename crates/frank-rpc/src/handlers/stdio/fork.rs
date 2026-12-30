use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::fork::Fork;
use crate::port::RpcChat;
use crate::session::print_warnings;

/// Refused on an idle chat: forking needs the chat mutable, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} needs the chat mutable or writes the session, so it runs through idle_mut")
}

/// Forks the chat at `entry_id` and replies with the forked user message's text, as pi does.
pub(crate) fn idle_mut(chat: &mut impl RpcChat, Fork { entry_id }: Fork) -> Result<Option<Value>> {
    let text = chat.fork(&entry_id)?;
    print_warnings(chat);
    Ok(Some(json!({"text": text, "cancelled": false})))
}
