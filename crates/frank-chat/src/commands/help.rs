use super::entries::{Command, CommandDef, Timing, defs, no_arguments};
use crate::app::Ui;
use frank_chat_input::keymap::{Action, ChatKeys};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Help,
    timing: Timing::Immediate,
    name: "help",
    description: "Show this command list.",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/help`: the command list, then the keys the chat answers to.
pub(in crate) async fn run(ui: &mut Ui<'_>, _chat: &Chat, _rest: &str) -> bool {
    ui.state.push_notice(text(
        &ui.prefs.keys,
        &ui.look.theme.footer.segment_separator,
    ));
    true
}

/// One `/name — description` line per command, then a `keys:` line whose key labels come from the
/// chat's key bindings. The lines are joined with `\n`, and the keys are joined with `separator`.
/// An unbound action has no entry, and with none bound there is no `keys:` line.
pub(super) fn text(keys: &ChatKeys, separator: &str) -> String {
    let mut lines: Vec<String> = defs()
        .map(|def| format!("/{} — {}", def.name, def.description))
        .collect();
    let bindings = [
        (Action::Send, "send"),
        (Action::Newline, "newline"),
        (Action::Interrupt, "interrupt"),
        (Action::Expand, "expand"),
        (Action::Quit, "quit"),
    ]
    .into_iter()
    .filter_map(|(action, name)| {
        let label = keys.label(action);
        (!label.is_empty()).then(|| format!("{label} {name}"))
    })
    .collect::<Vec<_>>()
    .join(separator);
    if !bindings.is_empty() {
        lines.push(format!("keys: {bindings}"));
    }
    lines.join("\n")
}
