use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::rewind::Rewind;
use crate::port::RpcChat;

/// Drops the last `turns` turns and reports the entries kept and removed.
pub(crate) fn idle(chat: &impl RpcChat, Rewind { turns }: Rewind) -> Result<Option<Value>> {
    Ok(Some(chat.rewind(turns)?))
}
