use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::follow_up::FollowUp;
use crate::port::RpcChat;
use crate::session::queued;

/// Queues `message` as a follow-up on an idle chat.
pub(crate) fn idle(
    chat: &impl RpcChat,
    FollowUp { message, images }: FollowUp,
) -> Result<Option<Value>> {
    let id = chat.follow_up_images(&message, images)?;
    Ok(queued(&id))
}
