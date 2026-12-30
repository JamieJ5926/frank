use anyhow::{Result, bail};
use serde_json::Value;

use crate::commands::stdio::new_session::NewSession;
use crate::port::RpcChat;
use crate::session::{not_cancelled, print_warnings};

/// Refused on an idle chat: a new session replaces the chat, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} replaces the chat, so it runs through idle_mut")
}

/// Starts a new session in place of the chat. A non-empty `parentSession` makes the new header name
/// it as its parent.
pub(crate) async fn idle_mut(
    chat: &mut impl RpcChat,
    NewSession { parent_session }: NewSession,
) -> Result<Option<Value>> {
    match parent_session.filter(|parent| !parent.is_empty()) {
        Some(parent) => chat.new_session_with_parent(&parent).await?,
        None => chat.new_session().await?,
    }
    print_warnings(chat);
    Ok(not_cancelled())
}
