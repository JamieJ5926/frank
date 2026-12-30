use anyhow::{Result, bail};
use serde_json::Value;

use crate::commands::stdio::set_fast_mode::SetFastMode;
use crate::port::RpcChat;

/// Refused on an idle chat: fast mode runs through `idle_mut`, which sets the chat's flag.
pub(crate) fn idle(kind: &str) -> Result<Option<Value>> {
    bail!("{kind} sets the chat's flag, so it runs through idle_mut")
}

/// Turns fast mode on or off. Answers with no data. Idle and during a reply alike.
pub(crate) async fn run(
    chat: &impl RpcChat,
    SetFastMode { enabled }: SetFastMode,
) -> Result<Option<Value>> {
    chat.set_fast(enabled).await?;
    Ok(None)
}
