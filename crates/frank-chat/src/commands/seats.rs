use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use crate::cmd_info;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Seats,
    timing: Timing::Immediate,
    name: "seats",
    description: "List the loaded seats and their load problems",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/seats`: opens the seat report.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    ui.start_info(chat, cmd_info::Info::Seats);
    true
}
