use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::mirror::Mirror;
use crate::port::RpcChat;
use crate::session::mirror as mirror_chat;

/// The mirror snapshot. Busy and idle answer the same.
pub(crate) fn idle(
    chat: &impl RpcChat,
    Mirror {
        builtin,
        parts,
        max_bytes,
    }: Mirror,
) -> Result<Option<Value>> {
    Ok(Some(mirror_chat(chat, &builtin, parts, max_bytes)?))
}

pub(crate) fn busy(
    chat: &impl RpcChat,
    Mirror {
        builtin,
        parts,
        max_bytes,
    }: Mirror,
) -> Result<Option<Value>> {
    Ok(Some(mirror_chat(chat, &builtin, parts, max_bytes)?))
}
