use frank_theme::chat_theme;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use crate::cmd_theme;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Theme,
    timing: Timing::Immediate,
    name: "theme",
    description: "Select a theme (opens selector UI)",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/theme`: opens the theme selector.
pub(in crate) async fn run(ui: &mut Ui<'_>, _chat: &Chat, _rest: &str) -> bool {
    let picker_max_visible = ui.look.picker_max_visible;
    let themes = chat_theme::theme_names(ui.agent_dir);
    let auto_picks = chat_theme::theme_name(
        chat_theme::AUTO_THEME,
        &ui.prefs.light_theme,
        &ui.prefs.dark_theme,
    );
    cmd_theme::open(
        &mut ui.state,
        &themes,
        &ui.prefs.theme_choice,
        auto_picks,
        picker_max_visible,
    );
    true
}
