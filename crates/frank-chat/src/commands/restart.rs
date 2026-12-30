use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Restart,
    timing: Timing::Immediate,
    name: "restart",
    description: "Restart Frank on the installed binary, resuming this session",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/restart`: asks the loop to restart Frank on the installed binary.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    ui.request_restart();
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
