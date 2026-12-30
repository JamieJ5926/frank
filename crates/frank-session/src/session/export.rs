//! Plain-text transcript of the active branch, one tagged line per entry.
//! Source: earlier Frank release/crates/frank_session/src/export.rs (`export_text_string`, `render_event`,
//! `one_line`). Thinking blocks are left out; the donor renders reasoning as `Thinking:` lines.

use anyhow::Result;
use frank_types::handover::{Piece, RoundRun, pieces};
use frank_types::{AssistantContent, Message, UserContent, UserMessageContent};
use serde_json::Value;

use super::entries::SessionEntry;
use super::store::{SessionManager, user_message_text};

/// The active branch as text: each line is `{seq:04} Tag: body`, root to leaf. A tool call adds a
/// `Tool call:` line under the assistant line that made it. A reply that answers a round shows its
/// hand-over block as the block's line, with the readable text under it.
pub fn text_transcript(manager: &SessionManager) -> Result<String> {
    let mut out = String::new();
    let mut round = RoundRun::default();
    for entry in manager.get_branch(None)? {
        if let SessionEntry::Message(message) = &*entry {
            round.see(&message.message);
        }
        let seq = manager.seq_of(entry.id()).unwrap_or(0);
        for line in entry_lines(&entry, round.open()) {
            out.push_str(&format!("{seq:04} {line}\n"));
        }
    }
    Ok(out)
}

fn entry_lines(entry: &SessionEntry, round_open: bool) -> Vec<String> {
    match entry {
        SessionEntry::Message(message) => message_lines(&message.message, round_open),
        SessionEntry::ModelChange(change) => {
            vec![format!("Model: {}/{}", change.provider, change.model_id)]
        }
        SessionEntry::ThinkingLevelChange(change) => {
            vec![format!("Thinking level: {}", change.thinking_level)]
        }
        SessionEntry::Compaction(compaction) => vec![format!(
            "Compact: first_kept={} {}",
            compaction.first_kept_entry_id,
            one_line(&compaction.summary)
        )],
        SessionEntry::BranchSummary(summary) => vec![format!(
            "Branch summary: from={} {}",
            summary.from_id,
            one_line(&summary.summary)
        )],
        SessionEntry::SessionInfo(info) => vec![format!(
            "Session name: {}",
            info.name.as_deref().map(one_line).unwrap_or_default()
        )],
        SessionEntry::RequestEnvelope(_) | SessionEntry::SystemPrompt(_) => Vec::new(),
        SessionEntry::BriefAmend(amend) => vec![format!("Brief amended: {}", amend.section)],
        SessionEntry::FixedContextNote(note) => vec![format!("Fixed context: {}", note.note)],
        SessionEntry::Call(call) => vec![format!("Call: {}", call.id)],
        SessionEntry::Label(label) => vec![format!(
            "Label: target={} {}",
            label.target_id,
            label.label.as_deref().map(one_line).unwrap_or_default()
        )],
        SessionEntry::BashExecution(bash) => vec![format!(
            "Bash: {} exit={:?} cancelled={} {}",
            bash.run.command,
            bash.run.exit_code,
            bash.run.cancelled,
            one_line(&bash.run.output)
        )],
        SessionEntry::Goal(goal) => vec![format!(
            "Goal round {}/{} {}: {}",
            goal.record.round,
            goal.record.max_rounds,
            goal.record.phase.name(),
            one_line(&goal.record.objective)
        )],
        SessionEntry::Asks(asks) => vec![format!(
            "Ask {}: {}",
            asks.ask.phase.name(),
            one_line(&asks.ask.goal.objective)
        )],
        SessionEntry::Unknown(unknown) => vec![format!("Unknown: {}", unknown.kind)],
    }
}

fn message_lines(message: &Message, round_open: bool) -> Vec<String> {
    match message {
        Message::System(system) => vec![format!("System: {}", one_line(&system.content))],
        Message::User(user) => {
            vec![format!("User: {}", one_line(&content_text(&user.content)))]
        }
        Message::Custom(custom) if custom.custom_type == frank_types::ASK_ROUND_TYPE => {
            // A round Frank started: its one line, never as the user's words.
            let line = custom.details.as_ref().and_then(|details| details["line"].as_str());
            vec![one_line(line.unwrap_or(frank_types::ASK_ROUND_TYPE))]
        }
        Message::Custom(custom) => {
            let text = custom
                .advisor_body()
                .map_or_else(|| user_message_text(&custom.content), str::to_owned);
            vec![format!("User: {}", one_line(&text))]
        }
        Message::Assistant(assistant) => {
            let text: String = assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Text(text) => Some(text.text.as_str()),
                    AssistantContent::Thinking(_) | AssistantContent::ToolCall(_) => None,
                })
                .collect();
            let mut lines = assistant_lines(&text, round_open);
            lines.extend(assistant.content.iter().filter_map(|block| match block {
                AssistantContent::ToolCall(call) => Some(format!(
                    "Tool call: {} id={} args={}",
                    call.name,
                    call.id,
                    Value::Object(call.arguments.clone())
                )),
                AssistantContent::Text(_) | AssistantContent::Thinking(_) => None,
            }));
            lines
        }
        Message::ToolResult(result) => {
            let content = parts_text(&result.content);
            vec![format!(
                "Tool result: {} failed={} {}",
                result.tool_call_id,
                result.is_error,
                one_line(&content)
            )]
        }
    }
}

/// The lines of an assistant reply's text. A reply that answers a round draws its hand-over block as
/// the block's line, with the readable text under it, never as JSON; any other reply is one line.
fn assistant_lines(text: &str, round_open: bool) -> Vec<String> {
    if !round_open {
        return vec![format!("Assistant: {}", one_line(text))];
    }
    let mut lines = Vec::new();
    for piece in pieces(text, false) {
        match piece {
            Piece::Text(part) => lines.push(format!("Assistant: {}", one_line(part))),
            Piece::Block(handover) => {
                lines.push(format!("Assistant: {}", handover.line()));
                lines.extend(
                    handover
                        .readable()
                        .lines()
                        .map(|row| format!("    {row}").trim_end().to_owned()),
                );
            }
            // A finished reply holds no block that is still being written.
            Piece::Writing => {}
        }
    }
    lines
}

/// The text of a user message: one text block as stored, blocks joined with a space and a
/// picture shown as `[image]`, as `frank sessions show` prints them, so no picture is dropped.
fn content_text(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => text.clone(),
        UserMessageContent::Blocks(parts) => parts_text(parts),
    }
}

fn parts_text(parts: &[UserContent]) -> String {
    parts
        .iter()
        .map(|part| match part {
            UserContent::Text(text) => text.text.clone(),
            UserContent::Image(_) => "[image]".to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn one_line(text: &str) -> String {
    text.replace('\r', "\\r").replace('\n', "\\n")
}
