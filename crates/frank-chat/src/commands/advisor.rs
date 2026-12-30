use std::sync::Arc;

use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Advisor,
    timing: Timing::Immediate,
    name: "advisor",
    description: "Enable or disable turn review",
    argument_hint: Some("on|off"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&["on", "off"]))
}

/// `/advisor on|off`: turns the per-turn review on or off.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    match rest.trim() {
        "on" | "off" => match chat.set_advisor(rest.trim() == "on").await {
            Ok(()) => ui.state.push_notice(format!("Advisor {}", rest.trim())),
            Err(error) => ui.state.push_error(format!("{error:#}")),
        },
        _ => ui.state.push_error("Usage: /advisor on|off".to_owned()),
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
