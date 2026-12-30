use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Fork,
    // Opening the picker runs beside the reply; the fork it picks stops the reply first.
    timing: Timing::StopsReply {
        why: "a fork writes a new session from an earlier message; the daemon has no fork op in its busy_line (frank-rpc session.rs)",
    },
    name: "fork",
    description: "Create a new fork from a previous user message",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/fork`: opens the picker of the user messages to fork from.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    let picker_max_visible = ui.look.picker_max_visible;
    cmd_session::fork_picker(chat, &mut ui.state, picker_max_visible);
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
