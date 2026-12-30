use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_tree;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Tree,
    // Opening the browser runs beside the reply; the move it makes stops the reply at its pick.
    timing: Timing::StopsReply {
        why: "moving the leaf rewrites the transcript the reply appends to; the daemon has no tree op in its busy_line (frank-rpc session.rs)",
    },
    name: "tree",
    description: "Browse the session tree and move to an earlier point",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/tree`: opens the session tree picker.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    if let Some(why) = chat.outside_refusal() {
        ui.state.push_error(why.to_owned());
        return Ok(Next::Idle);
    }
    cmd_tree::open(chat, &mut ui.state);
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
