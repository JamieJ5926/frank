use std::sync::Arc;

use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::ArgumentCompletions;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Goal,
    timing: Timing::Queues {
        why: "a goal starts model turns of its own, and one turn runs at a time",
    },
    name: "goal",
    description: "Work on one objective in bounded rounds: /goal <objective>; /goal stop ends it",
    argument_hint: Some("<objective> | resume | stop"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&["resume", "stop"]))
}

/// `/goal <objective>` starts a goal, `/goal resume` picks one up, `/goal stop` ends it. The goal
/// run owns the sync, so it is returned as is.
pub(in crate) async fn run(
    ui: &mut Ui<'_>,
    chat: &Chat,
    rest: &str,
    keys: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Next> {
    ui.goal_command(chat, rest, keys).await
}
