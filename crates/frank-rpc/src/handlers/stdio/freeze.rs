use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::freeze::Freeze;
use crate::port::RpcChat;

/// Shows, sets or lifts the edit limit. Answers `dir`, the limit in force afterwards.
pub(crate) fn idle(chat: &impl RpcChat, op: Freeze) -> Result<Option<Value>> {
    Ok(Some(json!({ "dir": chat.freeze(op)? })))
}
