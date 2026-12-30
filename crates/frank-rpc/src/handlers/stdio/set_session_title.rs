use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::stdio::set_session_title::SetSessionTitle;
use crate::port::RpcChat;

/// Records the session's title and reports the title recorded.
pub(crate) fn idle(
    chat: &impl RpcChat,
    SetSessionTitle { text }: SetSessionTitle,
) -> Result<Option<Value>> {
    let recorded = chat.set_session_title(&text)?;
    Ok(Some(json!({"name": recorded})))
}
