use std::sync::Arc;

use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

// runtime/chat.rs install
pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Subagents,
    timing: Timing::Immediate,
    name: "subagents",
    description: "Turn subagents on or off for this session",
    argument_hint: Some("on|off"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&["on", "off"]))
}

/// `/subagents [on|off]`: turns subagents on or off for this session.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    let request = match rest.trim() {
        "" => None,
        "on" => Some(true),
        "off" => Some(false),
        _ => {
            ui.state.push_error("Usage: /subagents on|off".to_owned());
            return Ok(Next::Idle);
        }
    };
    match chat.subagents(request).await {
        Ok((on, applied)) => {
            if applied {
                ui.state
                    .push_notice(if on { "Subagents on" } else { "Subagents off" }.to_owned());
                if request == Some(true) && !on {
                    ui.state.push_notice(
                        "Subagents stay off: this profile sets task.maxRecursionDepth to 0"
                            .to_owned(),
                    );
                }
            } else {
                let texts = ui.state.texts();
                let notice = if on {
                    texts.saved_subagents_on_notice.clone()
                } else {
                    texts.saved_subagents_off_notice.clone()
                };
                ui.state.push_notice(notice);
                if request == Some(true) && !on {
                    ui.state.push_notice(
                        "Subagents stay off: this profile sets task.maxRecursionDepth to 0".to_owned(),
                    );
                }
            }
        }
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
