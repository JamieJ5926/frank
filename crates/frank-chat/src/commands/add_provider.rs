use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::add_provider_prompt::AddProvider;
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[
    CommandDef {
        command: Command::AddProvider,
        timing: Timing::Immediate,
        name: "add",
        description: "Add a provider: base address, then the API key (the key is never logged)",
        argument_hint: Some("provider"),
        arguments: no_arguments,
    },
];

/// `/add`: starts the prompt that asks for the name, the endpoint and the key.
pub(in crate) async fn run(ui: &mut Ui<'_>, _chat: &Chat, rest: &str) -> bool {
    match rest.trim() {
        "" | "provider" => {
            ui.state.add_provider = Some(AddProvider::begin());
            ui.state.push_notice(
                "add-provider: name, then endpoint, then key (key is not logged)".to_owned(),
            );
        }
        _ => ui.state.push_error("Usage: /add".to_owned()),
    }
    true
}
