use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_runtime::runtime::setup::Setup;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Logout,
    timing: Timing::Immediate,
    name: "logout",
    description: "Remove every stored key and key account row of a provider, and its descriptor (`frank provider rm`)",
    argument_hint: Some("[provider]"),
    arguments: no_arguments,
}];

pub(in crate) const USAGE: &str = "Usage: /logout <provider>";

/// `/logout <provider>`: removes the key account of an API-key provider through `frank provider rm`'s
/// owner. The result line shows as a notice; a refusal, such as an OAuth or device provider, shows as
/// the error.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    let name = rest.trim();
    if name.is_empty() {
        ui.state.push_notice(USAGE.to_owned());
        return true;
    }
    match Setup::load(chat.trust_override()).and_then(|setup| frank_commands::accounts::remove(&setup, name))
    {
        Ok(line) => ui.state.push_notice(line),
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    true
}
