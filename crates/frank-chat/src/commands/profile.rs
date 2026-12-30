use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_profile;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Profile,
    // `/profile <name>` stops the reply; the rule is in `entries::timing`.
    timing: Timing::Immediate,
    name: "profile",
    description: "Print the active profile, or switch to another one",
    argument_hint: Some("<name>"),
    arguments: no_arguments,
}];

/// `/profile`: prints the active profile, or switches to the named one.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    let picker_max_visible = ui.look.picker_max_visible;
    cmd_profile::profile(chat, &mut ui.state, rest, picker_max_visible).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
