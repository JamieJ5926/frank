use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::set_auto_retry::SetAutoRetry;
use crate::port::RpcChat;

/// Turns automatic retry on or off for this session, over the `retry` settings.
pub(crate) fn idle(
    chat: &mut impl RpcChat,
    SetAutoRetry { enabled }: SetAutoRetry,
) -> Result<Option<Value>> {
    chat.set_auto_retry_enabled(enabled);
    Ok(None)
}
