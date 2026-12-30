use frank_chan_types::{AccountId, ChannelId, ChatKind, InboundMessage, Sender, Thread};
use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct BotIdentity {
    pub id: i64,
    pub username: String,
}

#[derive(Deserialize)]
pub(crate) struct Update {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<Message>,
}

#[derive(Deserialize)]
pub(crate) struct Message {
    pub message_id: i64,
    pub date: i64,
    #[serde(default)]
    pub from: Option<User>,
    pub chat: Chat,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub caption: Option<String>,
    #[serde(default)]
    pub entities: Vec<Entity>,
    #[serde(default)]
    pub caption_entities: Vec<Entity>,
    #[serde(default)]
    pub sender_chat: Option<Chat>,
    #[serde(default)]
    pub message_thread_id: Option<i64>,
    #[serde(default)]
    pub reply_to_message: Option<Box<Message>>,
}

#[derive(Deserialize)]
pub(crate) struct User {
    pub id: i64,
    pub first_name: String,
    #[serde(default)]
    pub last_name: Option<String>,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Entity {
    #[serde(rename = "type")]
    pub kind: String,
    pub offset: usize,
    pub length: usize,
    #[serde(default)]
    pub user: Option<User>,
}

pub(crate) fn to_inbound(
    update: Update,
    me: &BotIdentity,
    channel: &ChannelId,
    account: &AccountId,
) -> Option<InboundMessage> {
    let message = update.message?;
    let (text, entities) = match (&message.text, &message.caption) {
        (Some(text), _) => (text.clone(), &message.entities),
        (None, Some(caption)) => (caption.clone(), &message.caption_entities),
        (None, None) => return None,
    };
    let kind = match message.chat.kind.as_str() {
        "private" => ChatKind::Direct,
        "group" | "supergroup" => ChatKind::Group,
        "channel" => ChatKind::Channel,
        _ => return None,
    };
    let (sender_id, name) = match (&message.from, &message.sender_chat) {
        (Some(from), _) => (from.id, display_name(from)),
        (None, Some(chat)) => (
            chat.id,
            chat.title.clone().unwrap_or_else(|| chat.id.to_string()),
        ),
        (None, None) => return None,
    };
    let mentioned = addressed_to_me(&message, entities, &text, me);
    Some(InboundMessage {
        sender: Sender {
            channel: channel.clone(),
            account: account.clone(),
            id: sender_id.to_string(),
            name: Some(name),
        },
        thread: Thread {
            chat: message.chat.id.to_string(),
            topic: message.message_thread_id.map(|t| t.to_string()),
        },
        kind,
        message_id: message.message_id.to_string(),
        text,
        mentioned,
        attachments: vec![],
        at_ms: (message.date.max(0) as u64) * 1000,
    })
}

fn display_name(user: &User) -> String {
    match (&user.username, &user.last_name) {
        (Some(username), _) => username.clone(),
        (None, Some(last)) => format!("{} {last}", user.first_name),
        (None, None) => user.first_name.clone(),
    }
}

fn addressed_to_me(message: &Message, entities: &[Entity], text: &str, me: &BotIdentity) -> bool {
    let units: Vec<u16> = text.encode_utf16().collect();
    let slice = |e: &Entity| -> Option<String> {
        let end = e.offset.checked_add(e.length)?;
        String::from_utf16(units.get(e.offset..end)?).ok()
    };
    let handle = format!("@{}", me.username);
    let by_entity = entities.iter().any(|e| match e.kind.as_str() {
        "mention" => slice(e).is_some_and(|s| s.eq_ignore_ascii_case(&handle)),
        "bot_command" => slice(e).is_some_and(|s| {
            s.to_ascii_lowercase()
                .ends_with(&handle.to_ascii_lowercase())
        }),
        "text_mention" => e.user.as_ref().is_some_and(|u| u.id == me.id),
        _ => false,
    });
    let replied_to_me = message
        .reply_to_message
        .as_ref()
        .and_then(|r| r.from.as_ref())
        .is_some_and(|u| u.id == me.id);
    by_entity || replied_to_me
}

/// Escapes the three characters Telegram's HTML parse mode reads as markup: `&`, `<` and `>`.
/// Without it, Telegram answers 400 to a message that contains them.
pub(crate) fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Splits the raw `text` into chunks whose escaped form is at most `max_units` UTF-16 units.
/// Each chunk is still raw; the caller escapes it before sending.
pub(crate) fn chunk_utf16(text: &str, max_units: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for ch in text.chars() {
        let width = match ch {
            '&' => "&amp;".len(),
            '<' | '>' => "&lt;".len(),
            _ => ch.len_utf16(),
        };
        if units + width > max_units && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(ch);
        units += width;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}
