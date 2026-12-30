use anyhow::Result;
use serde_json::{Value, json, to_value};

use crate::commands::stdio::get_messages::GetMessages;
use crate::port::RpcChat;
use crate::window::message_page;

/// The chat's transcript, the newest entries that fit the budget.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    GetMessages { paging }: GetMessages,
) -> Result<Option<Value>> {
    let history = chat.history_read().await?;
    let (window, messages) = message_page(chat, &history, paging)?;
    Ok(Some(
        json!({"messages": to_value(messages)?, "window": window}),
    ))
}
