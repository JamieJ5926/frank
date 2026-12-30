use anyhow::Result;
use frank_rpc::commands::stdio::freeze::Freeze;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Freeze,
    timing: Timing::Immediate,
    name: "freeze",
    description: "Limit edits to one directory",
    argument_hint: Some("[dir|off]"),
    arguments: no_arguments,
}];

/// What the limit does not reach, said wherever a limit is shown.
const COVERAGE: &str = "This covers the edit and write tools only: shell commands, eval code and the lanes it starts can still write elsewhere.";

/// `/freeze [dir|off]`: shows, sets or lifts the directory the edit and write tools are limited to.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<bool> {
    let op = match rest.trim() {
        "" => Freeze::Show,
        "off" => Freeze::Off,
        dir => Freeze::Set { dir: dir.to_owned() },
    };
    let set = matches!(op, Freeze::Set { .. });
    let none = if op == Freeze::Off { "Edit limit lifted." } else { "No edit limit is set. /freeze <dir> sets one." };
    match chat.freeze(op).await {
        Ok(Some(dir)) if set => ui.state.push_notice(format!("Edits limited to {dir} until /freeze off. {COVERAGE}")),
        Ok(Some(dir)) => ui.state.push_notice(format!("Edits are limited to {dir}. {COVERAGE}")),
        Ok(None) => ui.state.push_notice(none.to_owned()),
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    Ok(true)
}
