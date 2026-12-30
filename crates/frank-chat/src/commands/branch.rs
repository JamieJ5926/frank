use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Branch,
    timing: Timing::StopsReply {
        why: "forks the session at an entry the reply is still appending to",
    },
    name: "branch",
    description: "Fork the session at an entry seq",
    argument_hint: Some("[N]"),
    arguments: no_arguments,
}];

/// `/branch [N]`: forks the session at entry seq N, or at the leaf when none is given.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    cmd_session::branch(chat, &mut ui.state, rest).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
