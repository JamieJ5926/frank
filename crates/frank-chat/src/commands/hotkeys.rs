use frank_tui::key_text;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_input::keymap::{Action, ChatKeys};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Hotkeys,
    timing: Timing::Immediate,
    name: "hotkeys",
    description: "Show all keyboard shortcuts",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/hotkeys`: the keyboard shortcuts the chat answers to.
pub(in crate) async fn run(ui: &mut Ui<'_>, _chat: &Chat, _rest: &str) -> bool {
    ui.state.push_notice(text(&ui.prefs.keys));
    true
}

/// The `/hotkeys` report: one `keys — description` line per chat action that has a key, in
/// `Action::ALL` order. The keys are the chat's resolved keys, so the report lists only keys the
/// chat answers to.
pub(super) fn text(keys: &ChatKeys) -> String {
    Action::ALL
        .iter()
        .filter(|&&action| !keys.keys(action).is_empty())
        .map(|&action| {
            let labels: Vec<String> = keys.keys(action).iter().map(|key| key_text(key)).collect();
            format!("{} — {}", labels.join(", "), action.description())
        })
        .collect::<Vec<_>>()
        .join("\n")
}
