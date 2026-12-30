use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::share::Share;
use crate::port::RpcChat;

/// Uploads the chat's HTML page and reports the share it made.
pub(crate) async fn idle(chat: &impl RpcChat, _: Share) -> Result<Option<Value>> {
    Ok(Some(chat.share_page().await?))
}
