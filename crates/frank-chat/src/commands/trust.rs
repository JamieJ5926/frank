use anyhow::{Result, bail};
use frank_runtime::runtime::setup::Setup;
use frank_runtime::trust;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Trust,
    timing: Timing::Immediate,
    name: "trust",
    description: "Trust or distrust this project's own config (`yes` or `no`); no argument shows it",
    argument_hint: Some("[yes|no]"),
    arguments: no_arguments,
}];

/// `/trust [yes|no]`: with no argument, the stored decision for the cwd; with `yes` or `no`, writes
/// it into the trust store. The decision applies when Frank next loads the project.
pub(in crate) fn text(setup: &Setup, rest: &str) -> Result<String> {
    let cwd = setup.cwd.display();
    match rest.trim() {
        "" => Ok(
            match trust::stored_decision(&setup.agent_dir, &setup.cwd)? {
                Some(true) => format!("trust for {cwd}: yes"),
                Some(false) => format!("trust for {cwd}: no"),
                None => format!("trust for {cwd}: none"),
            },
        ),
        word @ ("yes" | "no") => {
            trust::write_decision(&setup.agent_dir, &setup.cwd, word == "yes")?;
            Ok(format!(
                "trust for {cwd} set to {word}; it applies when Frank next loads this project (a restart)"
            ))
        }
        _ => bail!("Usage: /trust [yes|no]"),
    }
}

/// `/trust`: shows or writes the decision for this chat's working directory.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    match Setup::load(chat.trust_override()).and_then(|setup| text(&setup, rest)) {
        Ok(line) => ui.state.push_notice(line),
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    true
}
