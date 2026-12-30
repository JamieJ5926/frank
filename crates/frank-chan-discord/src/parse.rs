//! Pure parsing and splitting of Discord payloads. No I/O: the caller passes in what a lookup found.

use anyhow::{Result, bail};
use frank_chan_types::{Account, ChatKind, InboundMessage, Sender, Thread};
use serde_json::Value;

use crate::MAX_LENGTH;

/// Builds the inbound message of a MESSAGE_CREATE payload `d`. `thread_parent` is the parent
/// channel when the message's channel is a thread, else `None`. Returns `None` when the payload
/// has no author, channel or message id.
pub(crate) fn message_create(
    d: &Value,
    bot_id: &str,
    account: &Account,
    thread_parent: Option<&str>,
    at_ms: u64,
) -> Option<InboundMessage> {
    let author = d["author"]["id"].as_str()?;
    let channel = d["channel_id"].as_str()?;
    let message_id = d["id"].as_str()?;
    let (chat, topic) = match thread_parent {
        Some(parent) => (parent.to_owned(), Some(channel.to_owned())),
        None => (channel.to_owned(), None),
    };
    let mentioned = d["mentions"]
        .as_array()
        .is_some_and(|users| users.iter().any(|u| u["id"].as_str() == Some(bot_id)));
    Some(InboundMessage {
        sender: Sender {
            channel: account.channel.clone(),
            account: account.id.clone(),
            id: author.to_owned(),
            name: d["author"]["username"].as_str().map(str::to_owned),
        },
        thread: Thread { chat, topic },
        kind: if d["guild_id"].is_null() {
            ChatKind::Direct
        } else {
            ChatKind::Group
        },
        message_id: message_id.to_owned(),
        text: d["content"].as_str().unwrap_or_default().to_owned(),
        mentioned,
        attachments: Vec::new(),
        at_ms,
    })
}

/// The parent channel of a thread channel object, or `None` when the channel is not a thread.
/// Discord channel types 10, 11 and 12 are the announcement, public and private thread kinds.
pub(crate) fn thread_parent(channel: &Value) -> Option<String> {
    if !matches!(channel["type"].as_u64(), Some(10..=12)) {
        return None;
    }
    channel["parent_id"].as_str().map(str::to_owned)
}

/// Splits `text` into chunks of at most `MAX_LENGTH` characters. Each chunk ends at the last
/// newline in its window (the newline stays with the chunk), else at the window's end.
/// One `char_indices` walk records byte bounds; later cuts index that list, so a long reply is linear.
pub(crate) fn chunks(text: &str) -> Result<Vec<String>> {
    if text.is_empty() {
        bail!("message text is empty");
    }
    // bounds[k] is the byte offset of character k; the last entry is text.len().
    let bounds: Vec<usize> = std::iter::once(0)
        .chain(text.char_indices().map(|(i, c)| i + c.len_utf8()))
        .collect();
    let nchars = bounds.len() - 1;
    let mut out = Vec::new();
    let mut start = 0usize;
    while nchars - start > MAX_LENGTH {
        let window_end = start + MAX_LENGTH;
        let window = &text[bounds[start]..bounds[window_end]];
        let cut = window
            .rfind('\n')
            .map_or(bounds[window_end], |i| bounds[start] + i + 1);
        out.push(text[bounds[start]..cut].to_owned());
        start = bounds.partition_point(|&b| b < cut);
    }
    out.push(text[bounds[start]..].to_owned());
    Ok(out)
}
