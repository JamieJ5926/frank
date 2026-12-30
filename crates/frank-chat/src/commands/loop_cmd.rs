use std::sync::Arc;

use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Loop,
    timing: Timing::Immediate,
    name: "loop",
    description: "Send a prompt again every interval while idle: /loop 5m <prompt>; /loop stop ends it",
    argument_hint: Some("<interval> <prompt> | stop"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&["stop"]))
}

/// `/loop <interval> <prompt>` starts the loop, `/loop stop` ends it.
pub(in crate) fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    ui.loop_command(rest);
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
