use anyhow::Result;
use serde_json::Value;

use crate::commands::stdio::steer::Steer;
use crate::port::RpcChat;
use crate::session::queued;

/// Queues `message` as a steering message on an idle chat.
pub(crate) fn idle(
    chat: &impl RpcChat,
    Steer {
        message,
        images,
        force,
        client_id,
        ..
    }: Steer,
) -> Result<Option<Value>> {
    let id = chat.steer_images(&message, images, force, client_id.as_deref())?;
    Ok(queued(&id))
}
