use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::get_available_thinking_levels::GetAvailableThinkingLevels;
use crate::port::RpcChat;

/// The thinking levels the chat can switch to, by name.
pub(crate) fn idle(chat: &impl RpcChat, _: GetAvailableThinkingLevels) -> Result<Option<Value>> {
    let levels: Vec<&str> = chat
        .available_thinking_levels()
        .iter()
        .map(|level| level.name())
        .collect();
    Ok(Some(json!({"levels": levels})))
}
