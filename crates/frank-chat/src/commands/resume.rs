use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[
    CommandDef {
        command: Command::Resume,
        timing: Timing::Immediate,
        name: "resume",
        description: "Resume a different session",
        argument_hint: None,
        arguments: no_arguments,
    },
];

/// `/resume`: opens the session picker.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    let picker_max_visible = ui.look.picker_max_visible;
    cmd_session::resume(chat, &mut ui.state, picker_max_visible).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
