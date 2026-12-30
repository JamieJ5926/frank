use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::set_advisor::SetAdvisor;
use crate::port::RpcChat;

/// Turns the advisor on or off. Answers with no data.
pub(crate) fn idle(chat: &impl RpcChat, SetAdvisor { on }: SetAdvisor) -> Result<Option<Value>> {
    chat.set_advisor(on);
    Ok(None)
}
