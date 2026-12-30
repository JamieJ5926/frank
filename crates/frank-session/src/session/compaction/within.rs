//! Serialises a conversation span only up to a byte budget for summary requests.

use super::serialize_conversation;
use frank_config::app::CompactionLimits;
use frank_types::Message;

/// `serialize_conversation(messages)` when it is at most `bytes` long, else None. It serialises one
/// message at a time and gives up as soon as the output passes `bytes`, so an oversize span is never
/// rendered whole. The parts of `serialize_conversation` are the non-empty per-message outputs in
/// order, joined by the same separator, so the bytes match it exactly.
pub(super) fn conversation_within(messages: &[Message], bytes: usize, lim: &CompactionLimits) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut total = 0;
    for message in messages {
        let part = serialize_conversation(std::slice::from_ref(message), lim);
        if part.is_empty() {
            continue;
        }
        if !parts.is_empty() {
            total += "\n\n".len();
        }
        total += part.len();
        if total > bytes {
            return None;
        }
        parts.push(part);
    }
    let mut whole = String::with_capacity(total);
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            whole.push_str("\n\n");
        }
        whole.push_str(part);
    }
    Some(whole)
}
