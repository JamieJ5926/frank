use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::set_auto_compaction::SetAutoCompaction;
use crate::port::RpcChat;

/// Turns automatic compaction on or off for this session, over `[compaction]`.
pub(crate) fn idle(
    chat: &mut impl RpcChat,
    SetAutoCompaction { enabled }: SetAutoCompaction,
) -> Result<Option<Value>> {
    chat.set_auto_compaction_enabled(enabled);
    Ok(None)
}
