use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::set_steering_mode::SetSteeringMode;
use crate::port::RpcChat;

/// Sets the steering queue's drain mode on the chat. `mode` is `all` or `one-at-a-time`.
pub(crate) fn idle(
    chat: &mut impl RpcChat,
    SetSteeringMode { mode }: SetSteeringMode,
) -> Result<Option<Value>> {
    chat.set_steering_mode(&mode)?;
    Ok(None)
}
