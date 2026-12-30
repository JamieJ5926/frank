use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use crate::cmd_info;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Usage,
    timing: Timing::Immediate,
    name: "usage",
    description: "Show usage totals over the saved sessions",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/usage`: opens the usage report over the saved sessions.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    ui.start_info(chat, cmd_info::Info::Usage);
    true
}
