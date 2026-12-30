use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::set_thinking_level::SetThinkingLevel;
use crate::port::RpcChat;

/// Sets the thinking level and reports the level that took effect, and the note its clamp raised. Idle
/// and during a reply alike.
pub(crate) fn run(
    chat: &impl RpcChat,
    SetThinkingLevel { level }: SetThinkingLevel,
) -> Result<Option<Value>> {
    let (applied, notice) = chat.set_thinking_level(level)?;
    Ok(Some(json!({"level": applied.name(), "notice": notice})))
}
