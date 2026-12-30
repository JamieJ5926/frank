use std::sync::Arc;

use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

const WORDS: [&str; 5] = ["dock", "pop", "min", "off", "design"];

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Panel,
    timing: Timing::Immediate,
    name: "panel",
    description: "Set the side panel to dock, pop, min or off, or flip its design; with no word it cycles",
    argument_hint: Some("<dock|pop|min|off|design>"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&WORDS))
}

/// `/panel [dock|pop|min|off|design]`: sets the side panel's mode, or cycles it with no word;
/// `design` flips classic and redesign.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    ui.panel_command(chat, rest);
    true
}
