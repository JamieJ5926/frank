use serde_json::Value;

use crate::commands::stdio::promote_follow_up::PromoteFollowUp;
use crate::port::RpcChat;
use crate::session::promote_follow_up as promote;

/// Moves the newest queued follow-up to the steering queue.
pub(crate) fn idle(chat: &impl RpcChat, _: PromoteFollowUp) -> Option<Value> {
    promote(chat)
}
