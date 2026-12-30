use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::set_goal::SetGoal;
use crate::port::RpcChat;

/// Records the goal and reports it back.
pub(crate) fn idle(chat: &impl RpcChat, SetGoal { record }: SetGoal) -> Result<Option<Value>> {
    Ok(Some(chat.record_goal_value(&record)?))
}
