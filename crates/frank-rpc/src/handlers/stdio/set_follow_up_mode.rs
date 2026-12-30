use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::set_follow_up_mode::SetFollowUpMode;
use crate::port::RpcChat;

/// Sets the follow-up queue's drain mode on the chat. `mode` is `all` or `one-at-a-time`.
pub(crate) fn idle(
    chat: &mut impl RpcChat,
    SetFollowUpMode { mode }: SetFollowUpMode,
) -> Result<Option<Value>> {
    chat.set_follow_up_mode(&mode)?;
    Ok(None)
}
