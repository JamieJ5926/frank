use crate::app::Ui;
use frank_chat_state::cmd_settings;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_chat_state::state::Overlay;

use super::entries::{Command, CommandDef, Timing, no_arguments};

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Settings,
    timing: Timing::Immediate,
    name: "settings",
    description: "Change a setting. Opens on the basic ones; Tab shows the rest.",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/settings`: opens the settings picker.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    let max_visible = ui.look.select_max_visible;
    let who = frank_settings::who_user("chat-settings", chat.session_id().as_deref());
    // The screen height the chat draws at (`render.rs` reads the same size); 0 when it cannot be read.
    let screen_rows = ui.terminal.size().map_or(0, |size| size.height);
    let opened = cmd_settings::Picker::open(
        chat.trust_override(),
        max_visible,
        screen_rows,
        ui.state.texts(),
        who,
    );
    match opened {
        Ok(picker) => ui.state.overlay = Overlay::Settings(Box::new(picker)),
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    true
}
