use frank_runtime::runtime::setup::Setup;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_state::cmd_studio;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Studio,
    timing: Timing::Immediate,
    name: "studio",
    description: "Preview a visual setting on a mini mockup, then save it.",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/studio`: opens the overlay over the settings the chat loaded.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    match Setup::load(chat.trust_override()) {
        Ok(setup) => ui
            .state
            .open_studio(cmd_studio::View::open(&setup.loaded.settings)),
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    true
}
