use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::leaf_id::LeafId;
use crate::port::RpcChat;

/// The id of the current leaf entry.
pub(crate) fn idle(chat: &impl RpcChat, _: LeafId) -> Result<Option<Value>> {
    Ok(Some(json!({"leafId": chat.leaf_id()})))
}
