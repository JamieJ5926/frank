use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::undo::Undo;
use crate::port::RpcChat;

/// Puts the last turn's file changes back, or back again, and reports one line per file.
pub(crate) async fn idle(chat: &impl RpcChat, Undo { redo }: Undo) -> Result<Option<Value>> {
    Ok(Some(chat.undo(redo).await?))
}
