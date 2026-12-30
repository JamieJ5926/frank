use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Name,
    timing: Timing::Immediate,
    name: "name",
    description: "Show the session name, or set it",
    argument_hint: Some("[name]"),
    arguments: no_arguments,
}];

/// `/name [name]`: shows the session name, or sets it when a name is given.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    cmd_session::title(chat, &mut ui.state, rest).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
