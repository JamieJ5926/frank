use std::sync::Arc;

use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::{Next, Ui};
use crate::cmd_daemon;
use frank_chat_remote::remote::RemoteChat as Chat;

const WORDS: [&str; 4] = ["status", "start", "restart", "stop"];

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Daemon,
    timing: Timing::Queues {
        why: "restart and stop end the daemon this reply runs in, so they wait for the reply to finish",
    },
    name: "daemon",
    description: "Show, start, restart or stop the daemon this chat runs on",
    argument_hint: Some("[status|start|restart|stop]"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&WORDS))
}

/// `/daemon`: shows, starts, restarts or stops the daemon the chat runs on.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    let picker_max_visible = ui.look.picker_max_visible;
    cmd_daemon::daemon(chat, &mut ui.state, rest, picker_max_visible).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
