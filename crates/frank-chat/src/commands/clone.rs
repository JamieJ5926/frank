use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Clone,
    timing: Timing::Immediate,
    name: "clone",
    description: "Duplicate the current session at the current position",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/clone`: duplicates the session at the current position.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    cmd_session::clone(chat, &mut ui.state).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
