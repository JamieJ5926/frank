use serde_json::Value;

use crate::commands::stdio::clear_queue::ClearQueue;
use crate::port::RpcChat;
use crate::session::clear_queue;

/// Drops the queued texts, all of them or only the ones named in `only`.
pub(crate) fn idle(chat: &impl RpcChat, ClearQueue { only }: ClearQueue) -> Option<Value> {
    clear_queue(chat, only)
}
