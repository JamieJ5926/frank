use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Rewind,
    timing: Timing::Queues {
        why: "moving the leaf rewrites the transcript the reply appends to, so it waits for the reply to finish",
    },
    name: "rewind",
    description: "Move the leaf back N user turns, or undo the last rewind",
    argument_hint: Some("[N | undo]"),
    arguments: no_arguments,
}];

/// `/rewind [N]`: moves the leaf back N user turns, one by default. `/rewind undo` brings the messages
/// of the last rewind back, as long as nothing was sent after it.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    match rest.trim() {
        "undo" | "0" => undo(ui, chat).await,
        _ => cmd_session::rewind(chat, &mut ui.state, rest).await,
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}

/// Undoes the last rewind, which the session takes as a rewind of 0 turns, and redraws the branch.
async fn undo(ui: &mut Ui<'_>, chat: &Chat) {
    match chat.rewind(0).await {
        Ok(_) => {
            ui.state.reset();
            cmd_session::draw_branch(chat, &mut ui.state);
            ui.state.push_row_notice("rewind undone: the messages are back".to_owned());
        }
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
}
