use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::clone::CloneRpc;
use crate::port::RpcChat;
use crate::session::print_warnings;

/// Refused on an idle chat: cloning needs the chat mutable, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} needs the chat mutable or writes the session, so it runs through idle_mut")
}

/// Copies the session while a turn runs: the copy holds what the session has saved so far and the chat stays on its session.
pub(crate) fn busy(chat: &impl RpcChat) -> Result<Option<Value>> {
    let path = chat.copy_session()?;
    print_warnings(chat);
    Ok(Some(json!({"sessionFile": path, "switched": false})))
}

/// Clones the session and reports the new session file.
pub(crate) fn idle_mut(chat: &mut impl RpcChat, _: CloneRpc) -> Result<Option<Value>> {
    let path = chat.clone_session()?;
    print_warnings(chat);
    Ok(Some(json!({"sessionFile": path})))
}
