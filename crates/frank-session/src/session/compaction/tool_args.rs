//! Cuts for the long parts of the summary transcript.

use std::borrow::Cow;

use frank_types::ToolCall;
use serde_json::Value;

/// The argument keys under which the write and edit tools carry file content.
const FILE_CONTENT_KEYS: [&str; 5] = ["content", "oldText", "newText", "patch", "anchor"];

/// `call` with its file-content arguments cut to `max_chars`, the one cut a summary request makes to
/// a call: `serialize_conversation` and the carried block both render through it. Only a `write` or `edit`
/// call carries file content, and only when its `path` names a file: `agent://`, `fr://` and
/// `proc://` take a message or arguments under `content`, which stay whole, as does any address form
/// added later. `conflict://` is the one address whose content goes into a file. A call with no
/// `path` is an `anchor` edit, whose payload names its own files.
pub(super) fn with_file_content_cut(call: &ToolCall, max_chars: usize) -> Cow<'_, ToolCall> {
    let names_a_file = call
        .arguments
        .get("path")
        .and_then(Value::as_str)
        .is_none_or(|path| !path.contains("://") || path.starts_with("conflict://"));
    if !matches!(call.name.as_str(), "write" | "edit") || !names_a_file {
        return Cow::Borrowed(call);
    }
    let mut cut = call.clone();
    for (key, value) in &mut cut.arguments {
        cut_file_content(key, value, max_chars);
    }
    Cow::Owned(cut)
}

/// Cuts `value` when it is a string under a file-content `key`, and looks for such keys at any depth
/// below it, as in the `edits` array of an edit call.
fn cut_file_content(key: &str, value: &mut Value, max_chars: usize) {
    match value {
        Value::String(text) if FILE_CONTENT_KEYS.contains(&key) => {
            *text = truncate_for_summary(text, max_chars);
        }
        Value::Object(fields) => {
            for (key, value) in fields {
                cut_file_content(key, value, max_chars);
            }
        }
        Value::Array(items) => {
            for item in items {
                cut_file_content(key, item, max_chars);
            }
        }
        _ => {}
    }
}

pub(super) fn truncate_for_summary(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max_chars).collect();
    format!(
        "{kept}\n\n[... {} more characters truncated]",
        total - max_chars
    )
}
