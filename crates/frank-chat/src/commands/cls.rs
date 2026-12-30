use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[
    CommandDef {
        command: Command::ClearView,
        timing: Timing::Immediate,
        name: "cls",
        description: "Clear the view only, keeping context",
        argument_hint: None,
        arguments: no_arguments,
    },
];

/// `/cls`: the view-only clear. It empties the drawn transcript and repaints,
/// and keeps every transcript entry, the prompt cache and the session, so the model still
/// remembers everything. Contrast with `/new`, which starts a new session.
pub(in crate) async fn run(ui: &mut Ui<'_>, _chat: &Chat, _rest: &str) -> bool {
    ui.state.clear_view();
    true
}
