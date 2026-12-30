use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::cycle_thinking_level::CycleThinkingLevel;
use crate::port::RpcChat;
use crate::session::next_level;

/// Moves to the next available thinking level and reports the one applied.
pub(crate) fn idle(chat: &impl RpcChat, _: CycleThinkingLevel) -> Result<Option<Value>> {
    let levels = chat.available_thinking_levels();
    let current = chat.thinking().1;
    // An empty level list keeps the current level.
    let next = next_level(&levels, current).unwrap_or(current);
    let (applied, _) = chat.set_thinking_level(next)?;
    Ok(Some(json!({"level": applied.name()})))
}
