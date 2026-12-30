use std::path::Path;

use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_headless::replay::{self, ImportSource};

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Import,
    timing: Timing::Immediate,
    name: "import",
    description: "Import an Omp session file as a new session",
    argument_hint: Some("<file>"),
    arguments: no_arguments,
}];

pub(in crate) const USAGE: &str = "Usage: /import <file>";

/// Imports the session file `path` as a new session and returns its result line. The chat keeps its
/// session: the new file is named, and the chat does not switch to it.
pub(in crate) fn text(trust: Option<bool>, path: &str) -> Result<String> {
    let imported = replay::import_file(Path::new(path), ImportSource::Omp, trust)?;
    Ok(replay::import_line(&imported))
}

/// `/import <file>`: the result line shows as a notice, the failure as the error.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    let path = rest.trim();
    if path.is_empty() {
        ui.state.push_notice(USAGE.to_owned());
        return true;
    }
    match text(chat.trust_override(), path) {
        Ok(line) => ui.state.push_notice(line),
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    true
}
