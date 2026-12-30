use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::set_session_name::SetSessionName;
use crate::port::RpcChat;

/// Refused on an idle chat: the name entry is written through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} replaces the session's name entry, so it runs through idle_mut")
}

/// Records the session's trimmed name and reports the name recorded, which the chat reads back. An
/// empty name is refused, as pi does.
pub(crate) fn idle_mut(
    chat: &mut impl RpcChat,
    SetSessionName { name }: SetSessionName,
) -> Result<Option<Value>> {
    let name = name.trim();
    if name.is_empty() {
        bail!("Session name cannot be empty");
    }
    let recorded = chat.set_session_name(name)?;
    Ok(Some(json!({"name": recorded})))
}
