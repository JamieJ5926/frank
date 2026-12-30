use anyhow::{Result, bail};
use serde_json::Value;

use crate::commands::stdio::switch_session::SwitchSession;
use crate::port::RpcChat;
use crate::session::{not_cancelled, print_warnings};

/// Refused on an idle chat: switching replaces the chat, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} replaces the chat, so it runs through idle_mut")
}

/// Loads `session` into the chat.
pub(crate) async fn idle_mut(
    chat: &mut impl RpcChat,
    SwitchSession { session, .. }: SwitchSession,
) -> Result<Option<Value>> {
    chat.switch_session(&session).await?;
    print_warnings(chat);
    Ok(not_cancelled())
}
