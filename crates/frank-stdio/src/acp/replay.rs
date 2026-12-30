//! Session history as ACP replay: the transcript a `session/load` replays, and the `session/update`
//! each transcript message becomes.

use anyhow::{Result, anyhow, bail};
use frank_rpc::commands::stdio::get_messages::{GetMessages, Paging};
use frank_rpc::commands::{
    self,
    entries::{Op, RpcCommand},
};
use frank_rpc::host::Host;
use frank_rpc::protocol::{ServerMsg, TranscriptWindow};
use frank_types::{AssistantContent, Message, UserContent, UserMessageContent};
use serde_json::{Value, json};

/// The whole transcript of the session `host` is attached to, oldest first. GetMessages serves the
/// newest window that fits the budget, so older windows are read by passing the last `firstIndex`
/// back as `beforeIndex` until a window starts at 0.
pub(super) async fn transcript(host: &Host) -> Result<Vec<Message>> {
    let mut windows = Vec::new();
    let mut before_index = None;
    loop {
        let command = RpcCommand::GetMessages(GetMessages {
            paging: Paging {
                before_index,
                max_bytes: None,
            },
        });
        let mut data = match host
            .call(Op::Rpc(commands::rpc::Rpc {
                command: serde_json::to_string(&command)?,
            }))
            .await?
        {
            ServerMsg::Rpc { response, .. } if response.success => response
                .data
                .ok_or_else(|| anyhow!("transcript reply carries no data"))?,
            ServerMsg::Rpc { response, .. } => bail!(
                "{}",
                response.error.as_deref().unwrap_or("transcript read refused")
            ),
            ServerMsg::Error { message, .. } => bail!("{message}"),
            other => bail!("daemon did not return the transcript: {other:?}"),
        };
        let messages: Vec<Message> = serde_json::from_value(data["messages"].take())?;
        let window: TranscriptWindow = serde_json::from_value(data["window"].take())?;
        windows.push(messages);
        if window.first_index == 0 {
            break;
        }
        before_index = Some(window.first_index);
    }
    Ok(windows.into_iter().rev().flatten().collect())
}

/// The `session/update` a transcript message replays as: a user or agent text chunk. System, tool
/// result and custom messages, and an agent message with no text, replay nothing.
pub(super) fn replay_update(message: &Message) -> Option<Value> {
    let (kind, text) = match message {
        Message::User(user) => (
            "user_message_chunk",
            match &user.content {
                UserMessageContent::Text(text) => text.clone(),
                UserMessageContent::Blocks(blocks) => blocks
                    .iter()
                    .filter_map(|block| match block {
                        UserContent::Text(part) => Some(part.text.as_str()),
                        UserContent::Image(_) => None,
                    })
                    .collect::<String>(),
            },
        ),
        Message::Assistant(reply) => (
            "agent_message_chunk",
            reply
                .content
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Text(part) => Some(part.text.as_str()),
                    AssistantContent::Thinking(_) | AssistantContent::ToolCall(_) => None,
                })
                .collect::<String>(),
        ),
        Message::System(_) | Message::ToolResult(_) | Message::Custom(_) => return None,
    };
    if text.is_empty() {
        return None;
    }
    Some(json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}))
}
