use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Home,
    timing: Timing::Immediate,
    name: "home",
    description: "Daemon sessions and agents: attach, start, cancel",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/home`: opens the daemon sessions and agents view.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    ui.open_home(chat);
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
