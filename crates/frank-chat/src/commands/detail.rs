use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Detail,
    timing: Timing::Immediate,
    name: "detail",
    description: "Toggle full detail: error text and tool cards",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/detail`: toggles the full detail view of error text and tool cards.
pub(in crate) async fn run(ui: &mut Ui<'_>, _chat: &Chat, _rest: &str) -> bool {
    ui.state.toggle_expanded();
    true
}
