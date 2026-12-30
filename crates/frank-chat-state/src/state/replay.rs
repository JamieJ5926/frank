//! One assistant reply drawn as the live events drew it, so a reloaded session shows the same rows
//! and closes its turns with the same footer lines.

use super::stream::{ABORTED_TEXT, tool_card};
use super::transcript::{error_row, is_blank, round_rows};
use super::*;

impl ChatState {
    /// One reply as `apply` shows it live. A call without a result stays pending; a reply that
    /// aborted or failed settles its calls as failed, and an aborted reply is marked interrupted.
    /// Reasoning tokens are stamped on the last thinking row by `record_reply`, not here. `round` is
    /// whether a round is open when the reply is placed: its text then draws its hand-over as a line.
    pub(super) fn replay_reply(
        &self,
        reply: &AssistantMessage,
        rows: &mut Rows,
        turn: &mut TurnOwner,
        round: bool,
    ) {
        let time = self.time_at(reply.timestamp);
        let first = rows.len();
        for block in reply.content.iter().filter(|block| !is_blank(block)) {
            match block {
                AssistantContent::Text(text) if round => {
                    for entry in round_rows(&text.text, false, &time) {
                        let fold = turn.fold_of(&entry);
                        rows.push_fold(entry, fold);
                    }
                }
                AssistantContent::Thinking(thinking) => {
                    let entry = Entry::Thinking {
                        text: thinking.thinking.clone(),
                        streaming: false,
                        seconds: None,
                        cut: false,
                        tokens: None,
                    };
                    let fold = turn.fold_of(&entry);
                    rows.push_fold(entry, fold)
                }
                AssistantContent::Text(text) => {
                    let entry = Entry::Assistant {
                        text: text.text.clone(),
                        streaming: false,
                        time: Some(time.clone()),
                        interrupted: false,
                    };
                    let fold = turn.fold_of(&entry);
                    rows.push_fold(entry, fold);
                }
                AssistantContent::ToolCall(call) => {
                    let mut card = tool_card(
                        call.id.clone(),
                        call.name.clone(),
                        &call.arguments,
                        &self.texts,
                    );
                    match reply.stop_reason {
                        StopReason::Aborted
                            if frank_tools_lanes::tools::ask::is_ask_call(
                                &call.name,
                                &call.arguments,
                            ) =>
                        {
                            card.status = ToolStatus::Cancelled;
                            card.body = CardBody::Text(self.texts.tool_cancelled_text.clone());
                        }
                        StopReason::Aborted => {
                            card.status = ToolStatus::Failed;
                            card.body = CardBody::Text(ABORTED_TEXT.to_owned());
                        }
                        StopReason::Error => {
                            card.status = ToolStatus::Failed;
                            card.body = CardBody::Text(
                                reply
                                    .error_message
                                    .clone()
                                    .unwrap_or_else(|| "Error".to_owned()),
                            );
                        }
                        _ => {}
                    }
                    rows.push_fold(Entry::Tool(card), turn.next_fold());
                }
            }
        }
        if reply.stop_reason == StopReason::Aborted {
            let pushed = rows.len() > first;
            match rows.last_mut() {
                Some(Entry::Assistant { interrupted, .. }) if pushed => *interrupted = true,
                _ => {
                    if let Some(Entry::Thinking { cut, .. }) = rows.last_mut() {
                        *cut = true;
                    }
                    let entry = Entry::Assistant {
                        text: String::new(),
                        streaming: false,
                        time: Some(time),
                        interrupted: true,
                    };
                    let fold = turn.fold_of(&entry);
                    rows.push_fold(entry, fold);
                }
            }
        } else if reply.stop_reason == StopReason::Refusal {
            rows.push(Entry::Notice(refusal_text(reply)));
        } else if let Some(text) = failure_text(reply) {
            match reply.stop_reason {
                StopReason::Length => rows.push(Entry::Notice(text)),
                _ => error_row(rows, text),
            }
        }
    }
}
