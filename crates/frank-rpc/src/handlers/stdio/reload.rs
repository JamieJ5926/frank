use anyhow::{Result, bail};
use serde_json::Value;

use crate::commands::stdio::reload::Reload;
use crate::port::RpcChat;

/// Refused on an idle chat: reloading needs the chat mutable, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} needs the chat mutable or writes the session, so it runs through idle_mut")
}

/// Reloads the chat's configuration and reports the outcome.
pub(crate) async fn idle_mut(chat: &mut impl RpcChat, _: Reload) -> Result<Option<Value>> {
    Ok(Some(chat.reload().await?))
}

/// Reloads the shared generation while a turn runs. The run holds the agent, so the agent,
/// its tools and the MCP servers rebuild when the turn ends; the surfaces this answers with
/// are the ones the next turn reads.
pub(crate) fn busy(chat: &impl RpcChat) -> Result<Option<Value>> {
    Ok(Some(chat.reload_running()?))
}
