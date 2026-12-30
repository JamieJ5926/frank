use anyhow::{Result, bail};
use serde_json::Value;

use crate::commands::stdio::prompt::Prompt;
use crate::port::RpcChat;
use crate::session::queued;

/// A prompt runs a turn, which the caller starts; this path does not serve it.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} runs a turn, which this path does not serve")
}

/// A prompt sent while a turn runs, asking for a steering message.
pub(crate) fn busy_steer(
    chat: &impl RpcChat,
    Prompt {
        message,
        images,
        client_id,
        ..
    }: Prompt,
) -> Result<Option<Value>> {
    let id = chat.steer_images(&message, images, false, client_id.as_deref())?;
    Ok(queued(&id))
}

/// A prompt sent while a turn runs, asking for a follow-up.
pub(crate) fn busy_follow_up(
    chat: &impl RpcChat,
    Prompt {
        message, images, ..
    }: Prompt,
) -> Result<Option<Value>> {
    let id = chat.follow_up_images(&message, images)?;
    Ok(queued(&id))
}
