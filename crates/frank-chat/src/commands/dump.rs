use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Dump,
    timing: Timing::Immediate,
    name: "dump",
    description: "Write the rendered system prompt and the tool list to a file, and print its path",
    argument_hint: Some("[path]"),
    arguments: no_arguments,
}];

/// `/dump [path]`: writes the rendered system prompt and the tool list, and prints the path.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    cmd_session::dump(chat, &mut ui.state, rest).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
