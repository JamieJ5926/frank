use anyhow::{Result, bail};
use serde_json::{Value, json};

use crate::commands::stdio::set_vibe::SetVibe;
use crate::port::RpcChat;

/// Refused on an idle chat: vibe mode rebuilds the chat's tools and prompt, so it runs through `idle_mut`.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} rebuilds the chat's tools and prompt, so it runs through idle_mut")
}

/// Turns vibe mode on or off while a turn runs; the change applies before the next message. The reply says `applied: false`.
pub(crate) fn busy(chat: &impl RpcChat, SetVibe { on }: SetVibe) -> Result<Option<Value>> {
    chat.set_vibe_running(on)?;
    Ok(Some(json!({"applied": false})))
}

/// Turns vibe mode on or off. Answers with no data.
pub(crate) async fn idle_mut(
    chat: &mut impl RpcChat,
    SetVibe { on }: SetVibe,
) -> Result<Option<Value>> {
    chat.set_vibe(on).await?;
    Ok(None)
}
