use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde_json::Value;

use super::super::store_caps::{plain_path, rehydrate, resolve_transcript};
use super::prunes::{self, redact_pruned};
use super::{SessionManager, is_session_file_name, json_line};

/// What [`redact_message_text`] did to the entry.
pub enum Redacted {
    Rewritten,
    AlreadyRedacted,
}

/// Replaces the text of the message entry `entry_id` in the session file at `path` with `marker`,
/// under the write lease. A tool result's copies in prune entries are replaced with it, in the
/// same write. Only the changed lines are re-serialized; every other line is copied as it was
/// written.
pub fn redact_message_text(path: &Path, entry_id: &str, marker: &str) -> Result<Redacted> {
    if !path
        .file_name()
        .and_then(|file| file.to_str())
        .is_some_and(is_session_file_name)
    {
        bail!("not a session file name: {}", path.display());
    }
    if resolve_transcript(path).is_none() {
        bail!("session file is gone: {}", path.display());
    }
    let plain = plain_path(path);
    let Some(_lease) = SessionManager::acquire_write_lease_try(&plain)? else {
        bail!("session is being written: {}", path.display());
    };
    rehydrate(&plain)?;
    let bytes = fs::read(&plain)
        .with_context(|| format!("reading session file {}", path.display()))?;
    let lines: Vec<&[u8]> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
    let mut message_lines = Vec::new();
    let mut other_type: Option<String> = None;
    let mut prune_lines = Vec::new();
    for (index, raw) in lines.iter().enumerate() {
        let Ok(value) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        if value.get("id").and_then(Value::as_str) != Some(entry_id) {
            if value.get("type").and_then(Value::as_str) == Some(prunes::KIND) {
                prune_lines.push((index, value));
            }
            continue;
        }
        if value.get("type").and_then(Value::as_str) == Some("message") {
            message_lines.push((index, value));
        } else {
            let kind = value.get("type").and_then(Value::as_str).unwrap_or("untyped");
            other_type.get_or_insert_with(|| kind.to_owned());
        }
    }
    let (index, mut value) = match (message_lines.len(), other_type) {
        (0, None) => bail!("entry {entry_id} not found in {}", path.display()),
        (0 | 1, Some(kind)) => bail!(
            "entry {entry_id} in {} is a {kind} entry, not a message",
            path.display()
        ),
        (1, None) => message_lines.remove(0),
        (count, _) => bail!("entry {entry_id} appears {count} times in {}", path.display()),
    };
    let no_text =
        || anyhow::anyhow!("entry {entry_id} in {} has no text block", path.display());
    let rewrite_message = match value
        .get_mut("message")
        .and_then(|message| message.get_mut("content"))
        .ok_or_else(no_text)?
    {
        Value::String(text) => {
            let changed = text.as_str() != marker;
            if changed {
                *text = marker.to_owned();
            }
            changed
        }
        Value::Array(blocks) => {
            let is_text =
                |block: &Value| block.get("type").and_then(Value::as_str) == Some("text");
            let first = blocks.iter().position(is_text).ok_or_else(no_text)?;
            let changed = blocks[first].get("text").and_then(Value::as_str) != Some(marker);
            if changed {
                let mut kept_first = false;
                blocks.retain_mut(|block| {
                    if !is_text(block) {
                        return true;
                    }
                    if kept_first {
                        return false;
                    }
                    kept_first = true;
                    block["text"] = Value::String(marker.to_owned());
                    true
                });
            }
            changed
        }
        _ => return Err(no_text()),
    };
    // The lines to write anew, by their place in the file.
    let mut rewritten = HashMap::new();
    // Only a tool result has the two keys a prune record names its copy by.
    let message = &value["message"];
    if let (Some(call), Some(timestamp)) = (
        message.get("toolCallId").and_then(Value::as_str),
        message.get("timestamp").and_then(Value::as_u64),
    ) {
        for (at, mut entry) in prune_lines {
            if redact_pruned(&mut entry, call, timestamp, marker) {
                rewritten.insert(at, json_line(&entry)?);
            }
        }
    }
    if rewrite_message {
        rewritten.insert(index, json_line(&value)?);
    }
    if rewritten.is_empty() {
        return Ok(Redacted::AlreadyRedacted);
    }
    let mut out = Vec::with_capacity(bytes.len());
    for (at, raw) in lines.iter().enumerate() {
        match rewritten.get(&at) {
            Some(line) => out.extend_from_slice(line.as_bytes()),
            None => out.extend_from_slice(raw),
        }
    }
    frank_fs::durable_write::durable_write_private(&plain, &out)
        .with_context(|| format!("writing session file {}", path.display()))?;
    Ok(Redacted::Rewritten)
}
