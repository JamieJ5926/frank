use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

// (frank-rpc session.rs busy_line)
pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Share,
    timing: Timing::Immediate,
    name: "share",
    description: "Upload this session encrypted and print the link that opens it",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/share`: uploads the session encrypted and prints the link that opens it.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    cmd_session::share(chat, &mut ui.state).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
