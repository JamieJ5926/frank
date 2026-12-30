use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::get_goal_prompt::GetGoalPrompt;
use crate::port::RpcChat;

/// The prompt the goal command builds from the chat.
pub(crate) fn idle(chat: &impl RpcChat, _: GetGoalPrompt) -> Result<Option<Value>> {
    Ok(Some(json!({"prompt": chat.goal_prompt()?})))
}
