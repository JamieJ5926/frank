//! Imports an omp session JSONL file as a new Frank session.
//!
//! The whole file maps before a session exists, so a bad line leaves nothing on disk. Entries
//! with no Frank message (`model_change`, `title`, unknown kinds) are counted in [`Dropped`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use frank_types::{
    AssistantContent, AssistantMessage, JsonObject, Message, StopReason, TextContent, ToolCall,
    ToolResultMessage, Usage, UserContent, UserMessage, UserMessageContent,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::store::{SessionManager, flush_transcript_writer, millis_from_iso8601};

pub struct Imported {
    /// The new session file.
    pub path: PathBuf,
    pub messages: usize,
    /// Entries that carried no Frank message, counted by kind.
    pub dropped: Dropped,
}

/// Dropped entries counted by kind, in first-seen order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Dropped {
    kinds: Vec<(String, usize)>,
}

impl Dropped {
    fn count(&mut self, kind: &str) {
        match self.kinds.iter().position(|(k, _)| k == kind) {
            Some(i) => self.kinds[i].1 += 1,
            None => self.kinds.push((kind.to_owned(), 1)),
        }
    }

    pub fn total(&self) -> usize {
        self.kinds.iter().map(|(_, n)| n).sum()
    }

    pub fn kinds(&self) -> impl Iterator<Item = (&str, usize)> + '_ {
        self.kinds.iter().map(|(kind, n)| (kind.as_str(), *n))
    }
}

struct Mapped {
    messages: Vec<Message>,
    dropped: Dropped,
}

#[derive(Clone, Copy)]
pub enum ImportSource {
    Omp,
    Claude,
    Codex,
}

pub fn from_file(file: &Path, dir: &Path, source: ImportSource) -> Result<Imported> {
    let mapped = {
        let text =
            std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        match source {
            ImportSource::Omp => map(&text)?,
            ImportSource::Claude | ImportSource::Codex => map_foreign(&text, source)?,
        }
    };
    persist(file, dir, mapped)
}

fn persist(file: &Path, dir: &Path, mapped: Mapped) -> Result<Imported> {
    let mut session = SessionManager::create(dir);
    let path = session
        .path()
        .context("new session has no file path")?
        .to_path_buf();
    let messages = mapped.messages.len();
    for message in mapped.messages {
        session.append_message(message)?;
    }
    flush_transcript_writer();
    if !path.exists() {
        bail!(
            "{} has no user or assistant message, so no session was written",
            file.display()
        );
    }
    Ok(Imported {
        path,
        messages,
        dropped: mapped.dropped,
    })
}

fn map_foreign(text: &str, source: ImportSource) -> Result<Mapped> {
    let mut out = Mapped {
        messages: Vec::new(),
        dropped: Dropped::default(),
    };
    let mut tool_names = HashMap::new();
    for (index, raw) in text.lines().enumerate() {
        if raw.trim().is_empty() {
            continue;
        }
        let line = index + 1;
        let record: Value = serde_json::from_str(raw)
            .map_err(|e| anyhow!("foreign session line {line}: not JSON: {e}"))?;
        let kind = block_type(&record).unwrap_or("unknown");
        let timestamp = record.get("timestamp").cloned().unwrap_or(Value::Null);
        let mut entries = Vec::new();
        match source {
            ImportSource::Claude
                if (kind == "user" || kind == "assistant")
                    && record.get("isSidechain") != Some(&Value::Bool(true))
                    && record.get("isMeta") != Some(&Value::Bool(true)) =>
            {
                let Some(message) = record.get("message").and_then(Value::as_object) else {
                    bail!("Claude line {line}: missing message");
                };
                let mut message = message.clone();
                message.insert("role".into(), Value::String(kind.into()));
                if let Some(Value::Array(blocks)) = message.get("content").cloned() {
                    let mut parts = Vec::new();
                    for mut block in blocks {
                        match block_type(&block) {
                            Some("tool_result") if kind == "user" => {
                                if !parts.is_empty() {
                                    let mut user = message.clone();
                                    user.insert(
                                        "content".into(),
                                        Value::Array(std::mem::take(&mut parts)),
                                    );
                                    entries.push(Value::Object(user));
                                }
                                entries.push(serde_json::json!({"role":"toolResult", "toolCallId":block.get("tool_use_id"), "content":block.get("content").unwrap_or(&Value::String(String::new())), "isError":block.get("is_error")}));
                            }
                            Some("tool_use") if kind == "assistant" => {
                                if let Some(obj) = block.as_object_mut() {
                                    obj.insert("type".into(), Value::String("toolCall".into()));
                                    if let Some(input) = obj.remove("input") {
                                        obj.insert("arguments".into(), input);
                                    }
                                }
                                parts.push(block);
                            }
                            _ => parts.push(block),
                        }
                    }
                    if !parts.is_empty() {
                        message.insert("content".into(), Value::Array(parts));
                        entries.push(Value::Object(message));
                    }
                } else {
                    entries.push(Value::Object(message));
                }
            }
            ImportSource::Codex if kind == "response_item" => {
                let Some(payload) = record.get("payload") else {
                    bail!("Codex line {line}: missing payload");
                };
                match block_type(payload) {
                    Some("message") => {
                        let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                        if role == "user" || role == "assistant" {
                            let blocks = payload
                                .get("content")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let content: Vec<Value> = blocks
                                .into_iter()
                                .map(|mut b| {
                                    if matches!(block_type(&b), Some("input_text" | "output_text"))
                                    {
                                        b["type"] = Value::String("text".into());
                                    }
                                    b
                                })
                                .collect();
                            entries.push(serde_json::json!({"role":role, "content":content}));
                        }
                    }
                    Some("function_call" | "custom_tool_call") => {
                        let args = payload.get("arguments").or_else(|| payload.get("input"));
                        let args = args
                            .and_then(|v| {
                                if v.is_object() {
                                    Some(v.clone())
                                } else {
                                    v.as_str()
                                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                }
                            })
                            .filter(Value::is_object)
                            .unwrap_or_else(|| serde_json::json!({}));
                        entries.push(serde_json::json!({"role":"assistant", "content":[{"type":"toolCall", "id":payload.get("call_id").or_else(|| payload.get("id")), "name":payload.get("name"), "arguments":args}]}));
                    }
                    Some("function_call_output" | "custom_tool_call_output") => {
                        entries.push(serde_json::json!({"role":"toolResult", "toolCallId":payload.get("call_id"), "content":payload.get("output").unwrap_or(&Value::String(String::new()))}));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        if entries.is_empty() {
            out.dropped.count(kind);
        }
        for message in entries {
            let entry = serde_json::json!({"timestamp":timestamp, "message":message});
            if let Some(message) = map_message(&entry, line, &mut tool_names, &mut out.dropped)? {
                out.messages.push(message);
            }
        }
    }
    Ok(out)
}

fn map(text: &str) -> Result<Mapped> {
    let mut out = Mapped {
        messages: Vec::new(),
        dropped: Dropped::default(),
    };
    let mut header_seen = false;
    let mut tool_names = HashMap::new();
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        if raw.trim().is_empty() {
            continue;
        }
        let entry: Value =
            serde_json::from_str(raw).map_err(|e| anyhow!("omp line {line}: not JSON: {e}"))?;
        let kind = entry.get("type").and_then(Value::as_str);
        if !header_seen {
            match kind {
                Some("session") => {
                    header_seen = true;
                    continue;
                }
                Some("message") => bail!("omp line {line}: message before the session header"),
                other => {
                    out.dropped.count(other.unwrap_or("unknown"));
                    continue;
                }
            }
        }
        match kind {
            Some("session") => bail!("omp line {line}: second session header"),
            Some("message") => {
                if let Some(message) = map_message(&entry, line, &mut tool_names, &mut out.dropped)?
                {
                    out.messages.push(message);
                }
            }
            other => out.dropped.count(other.unwrap_or("unknown")),
        }
    }
    if !header_seen {
        bail!("omp file has no session header");
    }
    Ok(out)
}

fn map_message(
    entry: &Value,
    line: usize,
    tool_names: &mut HashMap<String, String>,
    dropped: &mut Dropped,
) -> Result<Option<Message>> {
    let Some(message) = entry.get("message").and_then(Value::as_object) else {
        bail!("omp line {line}: message entry missing message");
    };
    let timestamp = timestamp_of(entry, message);
    match message.get("role").and_then(Value::as_str) {
        Some("user") => {
            let content = UserMessageContent::Text(user_text(message, line, dropped)?);
            Ok(Some(Message::User(UserMessage { content, timestamp })))
        }
        Some("assistant") => assistant(message, line, timestamp, tool_names, dropped)
            .map(|m| Some(Message::Assistant(m))),
        Some("toolResult") => tool_result(message, line, timestamp, tool_names, dropped)
            .map(|m| Some(Message::ToolResult(m))),
        other => {
            dropped.count(other.unwrap_or("unknown"));
            Ok(None)
        }
    }
}

fn user_text(message: &Map<String, Value>, line: usize, dropped: &mut Dropped) -> Result<String> {
    let text = match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => {
            let mut text = String::new();
            for block in blocks {
                if block_type(block) == Some("text") {
                    if let Some(part) = block.get("text").and_then(Value::as_str) {
                        text.push_str(part);
                    }
                } else {
                    dropped.count(block_type(block).unwrap_or("unknown"));
                }
            }
            text
        }
        _ => bail!("omp line {line}: user message content is not a string or text blocks"),
    };
    if text.is_empty() {
        bail!("omp line {line}: user message has empty content");
    }
    Ok(text)
}

fn assistant(
    message: &Map<String, Value>,
    line: usize,
    timestamp: u64,
    tool_names: &mut HashMap<String, String>,
    dropped: &mut Dropped,
) -> Result<AssistantMessage> {
    let mut content = Vec::new();
    match message.get("content") {
        Some(Value::String(text)) => {
            content.push(AssistantContent::Text(TextContent { text: text.clone() }))
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                match block_type(block) {
                    Some("toolCall") => content.push(AssistantContent::ToolCall(Box::new(tool_call(
                        block, line, tool_names,
                    )?))),
                    Some(kind @ ("text" | "thinking")) => {
                        match AssistantContent::deserialize(block) {
                            Ok(part) => content.push(part),
                            Err(_) => dropped.count(kind),
                        }
                    }
                    other => dropped.count(other.unwrap_or("unknown")),
                }
            }
        }
        _ => bail!("omp line {line}: assistant message missing content"),
    }
    let has_tool_call = content
        .iter()
        .any(|part| matches!(part, AssistantContent::ToolCall(_)));
    let stop_reason = match message.get("stopReason") {
        Some(value) => field::<StopReason>(value, line, "stopReason")?,
        None if has_tool_call => StopReason::ToolUse,
        None => StopReason::Stop,
    };
    let usage = match message.get("usage") {
        Some(value) => field::<Usage>(value, line, "usage")?,
        None => Usage::default(),
    };
    Ok(AssistantMessage {
        content,
        api: str_field(message, "api"),
        provider: str_field(message, "provider"),
        model: str_field(message, "model"),
        response_model: None,
        response_id: None,
        usage,
        stop_reason,
        error_message: None,
        timestamp,
        duration_ms: None,
        thinking_level: None,
        web_sources: Vec::new(),
        paused_blocks: Vec::new(),
        replay_key: None,
    })
}

fn tool_call(
    block: &Value,
    line: usize,
    tool_names: &mut HashMap<String, String>,
) -> Result<ToolCall> {
    let Some(id) = block.get("id").and_then(Value::as_str) else {
        bail!("omp line {line}: toolCall missing id");
    };
    let Some(name) = block.get("name").and_then(Value::as_str) else {
        bail!("omp line {line}: toolCall missing name");
    };
    let arguments: JsonObject = match block.get("arguments") {
        Some(Value::Object(arguments)) => arguments.clone(),
        _ => JsonObject::new(),
    };
    tool_names.insert(id.to_owned(), name.to_owned());
    Ok(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
        arguments_error: None,
        thought_signature: None,
    })
}

fn tool_result(
    message: &Map<String, Value>,
    line: usize,
    timestamp: u64,
    tool_names: &HashMap<String, String>,
    dropped: &mut Dropped,
) -> Result<ToolResultMessage> {
    let Some(call_id) = message.get("toolCallId").and_then(Value::as_str) else {
        bail!("omp line {line}: toolResult missing toolCallId");
    };
    let seen = tool_names.get(call_id);
    let tool_name = match (message.get("toolName").and_then(Value::as_str), seen) {
        (Some(name), Some(seen)) if name != seen => {
            bail!("omp line {line}: toolName {name:?} differs from {seen:?} on call {call_id:?}")
        }
        (Some(name), _) => name.to_owned(),
        (None, Some(seen)) => seen.clone(),
        (None, None) => String::new(),
    };
    let content = match message.get("content") {
        Some(Value::String(text)) => vec![UserContent::Text(TextContent { text: text.clone() })],
        Some(Value::Array(blocks)) => {
            let mut kept = Vec::new();
            for block in blocks {
                match block_type(block) {
                    Some("text") => match UserContent::deserialize(block) {
                        Ok(part) => kept.push(part),
                        Err(_) => dropped.count("text"),
                    },
                    other => dropped.count(other.unwrap_or("unknown")),
                }
            }
            kept
        }
        _ => bail!("omp line {line}: toolResult missing content"),
    };
    let is_error = message
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(ToolResultMessage {
        tool_call_id: call_id.to_owned(),
        tool_name,
        content,
        details: None,
        is_error,
        timestamp,
        duration_ms: None,
    })
}

fn timestamp_of(entry: &Value, message: &Map<String, Value>) -> u64 {
    if let Some(ms) = message.get("timestamp").and_then(Value::as_u64) {
        return ms;
    }
    entry
        .get("timestamp")
        .and_then(Value::as_str)
        .map_or(0, millis_from_iso8601)
}

fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

fn str_field(object: &Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn field<'a, T: Deserialize<'a>>(value: &'a Value, line: usize, what: &str) -> Result<T> {
    T::deserialize(value).map_err(|e| anyhow!("omp line {line}: {what}: {e}"))
}
