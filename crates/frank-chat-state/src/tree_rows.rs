//! The session's entries as the `/tree` browser's rows, in file order. A tool result takes the call
//! that produced it, so the row can show the call's arguments.

use std::collections::{HashMap, HashSet};

use frank_session::session::assistant_text;
use frank_session::session::entries::CompactionMethod;
use frank_session::session::store::user_message_text;
use frank_session::session::{SessionEntry, UnknownEntry};
use frank_tui::{ToolCall, TreeEntry, TreeEntryKind};
use frank_types::{AssistantContent, JsonObject, Message, StopReason, UserContent};
use serde_json::Value;

use frank_headless::run::refusal_text;

/// The notice that counts the entries a transcript window leaves out, above the rows it draws. The
/// transcript and the `/tree` browser both draw it.
pub fn earlier_notice(count: usize) -> String {
    format!("{count} earlier entries not loaded")
}

/// The browser's rows for `entries`, in file order. A parent outside `entries` (the window starts
/// after it) makes its row a top-level one.
pub fn rows(entries: Vec<SessionEntry>, labels: &HashMap<String, String>) -> Vec<TreeEntry> {
    let calls = tool_calls(&entries);
    let call_parents = call_parents(&entries);
    let ids: HashSet<&str> = entries.iter().map(|entry| entry.id()).collect();
    entries
        .iter()
        .filter_map(|entry| row(entry, &calls, &call_parents, labels))
        .map(|mut row| {
            if row
                .parent_id
                .as_deref()
                .is_some_and(|parent| !ids.contains(parent))
            {
                row.parent_id = None;
            }
            row
        })
        .collect()
}

/// The leaf `/tree` opens on: the leaf itself, or the nearest ancestor with a row when the leaf is a
/// `call` entry, which has none.
pub fn visible_leaf(entries: &[SessionEntry], leaf: Option<&str>) -> Option<String> {
    kept_parent(leaf, &call_parents(entries))
}

/// Each `call` entry's parent, by id. A call is one HTTP attempt, not a row of the tree, and a
/// system prompt is the frozen prompt a session was built with, which has no row either.
fn call_parents(entries: &[SessionEntry]) -> HashMap<&str, Option<&str>> {
    entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Call(call) => Some((call.id.as_str(), call.parent_id.as_deref())),
            SessionEntry::RequestEnvelope(request) => {
                Some((request.id.as_str(), request.parent_id.as_deref()))
            }
            SessionEntry::SystemPrompt(prompt) => {
                Some((prompt.id.as_str(), prompt.parent_id.as_deref()))
            }
            _ => None,
        })
        .collect()
}

/// The nearest ancestor that has a row, skipping the `call` entries between. A repeated id is a
/// corrupt parent cycle, so the walk stops instead of spinning.
fn kept_parent(parent: Option<&str>, call_parents: &HashMap<&str, Option<&str>>) -> Option<String> {
    let mut parent = parent?;
    let mut seen = HashSet::new();
    while let Some(&grandparent) = call_parents.get(parent) {
        if !seen.insert(parent) {
            return None;
        }
        parent = grandparent?;
    }
    Some(parent.to_owned())
}

fn tool_calls(entries: &[SessionEntry]) -> HashMap<String, ToolCall> {
    let mut calls = HashMap::new();
    for entry in entries {
        let SessionEntry::Message(message) = entry else {
            continue;
        };
        let Message::Assistant(reply) = &message.message else {
            continue;
        };
        for block in &reply.content {
            if let AssistantContent::ToolCall(call) = block {
                calls.insert(call.id.clone(), tool_call(call));
            }
        }
    }
    calls
}

fn tool_call(call: &frank_types::ToolCall) -> ToolCall {
    let args = &call.arguments;
    ToolCall {
        name: call.name.clone(),
        path: text_arg(args, &["path", "file_path"]),
        offset: args.get("offset").and_then(Value::as_u64),
        limit: args.get("limit").and_then(Value::as_u64),
        command: text_arg(args, &["command"]),
        pattern: text_arg(args, &["pattern"]),
        args_json: serde_json::to_string(args).unwrap_or_default(),
    }
}

/// The first of `keys` that holds a non-empty string; an empty value counts as absent.
fn text_arg(args: &JsonObject, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        args.get(*key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })
}

fn row(
    entry: &SessionEntry,
    calls: &HashMap<String, ToolCall>,
    call_parents: &HashMap<&str, Option<&str>>,
    labels: &HashMap<String, String>,
) -> Option<TreeEntry> {
    let (kind, text) = match entry {
        SessionEntry::Call(_)
        | SessionEntry::RequestEnvelope(_)
        | SessionEntry::SystemPrompt(_) => return None,
        SessionEntry::Message(message) => message_row(&message.message, calls),
        SessionEntry::ModelChange(change) => (TreeEntryKind::ModelChange, change.model_id.clone()),
        SessionEntry::ThinkingLevelChange(change) => {
            (TreeEntryKind::ThinkingChange, change.thinking_level.clone())
        }
        SessionEntry::Compaction(compaction) => (
            TreeEntryKind::Compaction {
                tokens_before: compaction.tokens_before,
                handoff: compaction
                    .method
                    .as_ref()
                    .is_some_and(CompactionMethod::is_handoff),
            },
            compaction.summary.clone(),
        ),
        SessionEntry::BranchSummary(summary) => {
            (TreeEntryKind::BranchSummary, summary.summary.clone())
        }
        SessionEntry::SessionInfo(info) => (
            TreeEntryKind::SessionInfo,
            info.name.clone().unwrap_or_default(),
        ),
        SessionEntry::Label(label) => (
            TreeEntryKind::LabelEntry,
            label.label.clone().unwrap_or_default(),
        ),
        SessionEntry::Unknown(unknown) => unknown_row(unknown),
        SessionEntry::BashExecution(entry) => (TreeEntryKind::Bash, entry.run.command.clone()),
        SessionEntry::Goal(entry) => (
            TreeEntryKind::Custom,
            format!(
                "goal round {}/{} {}: {}",
                entry.record.round,
                entry.record.max_rounds,
                entry.record.phase.name(),
                entry.record.objective
            ),
        ),
        SessionEntry::Asks(entry) => (
            TreeEntryKind::Custom,
            format!("ask {}: {}", entry.ask.phase.name(), entry.ask.goal.objective),
        ),
        SessionEntry::BriefAmend(entry) => (
            TreeEntryKind::Custom,
            format!("brief amended: {}", entry.section),
        ),
        SessionEntry::FixedContextNote(_) => {
            (TreeEntryKind::Custom, "fixed context noted".to_owned())
        }
    };
    Some(TreeEntry {
        id: entry.id().to_owned(),
        parent_id: kept_parent(entry.parent_id(), call_parents),
        timestamp: entry.timestamp().to_owned(),
        kind,
        text,
        label: labels.get(entry.id()).cloned(),
    })
}

fn message_row(message: &Message, calls: &HashMap<String, ToolCall>) -> (TreeEntryKind, String) {
    match message {
        Message::System(system) => (
            TreeEntryKind::Other("system".to_owned()),
            system.content.clone(),
        ),
        Message::User(user) => (TreeEntryKind::User, frank_runtime::own_text(&user_message_text(&user.content)).to_owned()),
        Message::Custom(custom) => (
            TreeEntryKind::CustomMessage {
                custom_type: custom.custom_type.clone(),
            },
            custom
                .advisor_body()
                .or_else(|| frank_tools_lanes::tools::task::card::round_line(custom))
                .map_or_else(|| user_message_text(&custom.content), str::to_owned),
        ),
        Message::Assistant(reply) => {
            let kind = match reply.stop_reason {
                StopReason::Aborted => TreeEntryKind::AssistantAborted,
                StopReason::Error => {
                    TreeEntryKind::AssistantError(reply.error_message.clone().unwrap_or_default())
                }
                _ => TreeEntryKind::Assistant,
            };
            let text = assistant_text(&reply.content);
            let text = if text.is_empty() && reply.stop_reason == StopReason::Refusal {
                refusal_text(reply)
            } else {
                text
            };
            (kind, text)
        }
        Message::ToolResult(result) => (
            TreeEntryKind::ToolResult {
                tool: result.tool_name.clone(),
                call: calls.get(&result.tool_call_id).cloned(),
            },
            blocks_text(&result.content),
        ),
    }
}

fn unknown_row(unknown: &UnknownEntry) -> (TreeEntryKind, String) {
    let rest = &unknown.rest;
    let text = |name: &str| {
        rest.get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match unknown.kind.as_str() {
        "session_info" => (TreeEntryKind::SessionInfo, text("name")),
        "label" => (TreeEntryKind::LabelEntry, text("label")),
        "custom" => (TreeEntryKind::Custom, text("customType")),
        "context_edit" => (
            TreeEntryKind::ContextEdit {
                omit: rest.get("replacement") == Some(&Value::Null),
            },
            text("targetId"),
        ),
        kind => (TreeEntryKind::Other(kind.to_owned()), String::new()),
    }
}

fn blocks_text(blocks: &[UserContent]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            UserContent::Text(text) => Some(text.text.as_str()),
            UserContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
