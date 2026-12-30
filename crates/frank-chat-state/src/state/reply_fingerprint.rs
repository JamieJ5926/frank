use super::*;

/// What apart from its timestamp tells one finished reply from another: the provider's
/// `response_id` when it named one, else a hash of the reply's blocks. Two replies in the same
/// millisecond differ here unless they are the same reply re-emitted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ReplyFingerprint {
    Id(String),
    Content(u64),
}

impl ReplyFingerprint {
    /// The fingerprint of `reply`: its `response_id` when present, else a hash of its text,
    /// thinking and tool-call blocks in order.
    pub(super) fn of(reply: &AssistantMessage) -> Self {
        if let Some(id) = &reply.response_id {
            return Self::Id(id.clone());
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for block in &reply.content {
            match block {
                AssistantContent::Text(text) => {
                    0u8.hash(&mut hasher);
                    text.text.hash(&mut hasher);
                }
                AssistantContent::Thinking(thinking) => {
                    1u8.hash(&mut hasher);
                    thinking.thinking.hash(&mut hasher);
                    thinking.thinking_signature.hash(&mut hasher);
                    thinking.redacted.hash(&mut hasher);
                }
                AssistantContent::ToolCall(call) => {
                    2u8.hash(&mut hasher);
                    call.id.hash(&mut hasher);
                    call.name.hash(&mut hasher);
                    call.arguments_error.hash(&mut hasher);
                    call.thought_signature.hash(&mut hasher);
                    let mut entries: Vec<_> = call.arguments.iter().collect();
                    entries.sort_by(|left, right| left.0.cmp(right.0));
                    for (key, value) in entries {
                        key.hash(&mut hasher);
                        hash_value(value, &mut hasher);
                    }
                }
            }
        }
        Self::Content(hasher.finish())
    }
}

/// Hashes `value` with object keys in sorted order, so the same arguments hash alike whether
/// the map kept its insertion order or sorted it.
fn hash_value(value: &Value, hasher: &mut impl Hasher) {
    match value {
        Value::Null => 0u8.hash(hasher),
        Value::Bool(flag) => {
            1u8.hash(hasher);
            flag.hash(hasher);
        }
        Value::Number(number) => {
            2u8.hash(hasher);
            number.to_string().hash(hasher);
        }
        Value::String(text) => {
            3u8.hash(hasher);
            text.hash(hasher);
        }
        Value::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                hash_value(item, hasher);
            }
        }
        Value::Object(map) => {
            5u8.hash(hasher);
            map.len().hash(hasher);
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            for (key, entry) in entries {
                key.hash(hasher);
                hash_value(entry, hasher);
            }
        }
    }
}
