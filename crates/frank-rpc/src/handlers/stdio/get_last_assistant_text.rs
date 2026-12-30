use anyhow::Result;
use frank_types::{AssistantContent, Message};
use serde_json::{Value, json};

use crate::commands::stdio::get_last_assistant_text::GetLastAssistantText;
use crate::port::RpcChat;
use crate::session::is_empty_abort;

/// The text of the last assistant reply that has any.
pub(crate) async fn idle(chat: &impl RpcChat, _: GetLastAssistantText) -> Result<Option<Value>> {
    let history = chat.history_read().await?;
    let reply = history
        .iter()
        .rev()
        .filter_map(|message| match message {
            Message::Assistant(reply) => Some(reply),
            _ => None,
        })
        .find(|reply| !is_empty_abort(reply));
    let joined = reply.map(|reply| {
        reply
            .content
            .iter()
            .filter_map(|block| match block {
                AssistantContent::Text(part) => Some(part.text.as_str()),
                _ => None,
            })
            .collect::<String>()
    });
    let text = joined
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    Ok(Some(json!({"text": text})))
}
