use anyhow::{Result, bail};

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Undo,
    timing: Timing::Queues {
        why: "the reply may still edit the files it would put back, so it waits for the reply to finish",
    },
    name: "undo",
    description: "Put back the files the last turn changed",
    argument_hint: Some("[redo]"),
    arguments: no_arguments,
}];

/// What the record does not hold, said with every result.
const COVERAGE: &str = "Only edit and write calls are covered: changes made by shell commands, eval code, other tools or lanes stay as they are. The conversation is unchanged; /rewind moves it back.";

/// `/undo [redo]`: puts the last turn's file changes back, or back again.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    cmd_session::undo(chat, &mut ui.state, rest).await;
    Ok(Next::Idle)
}

/// Runs `/undo` with the argument `rest` and returns the text to show: a head, one line per file and
/// what is not covered.
pub(in crate) async fn text(chat: &Chat, rest: &str) -> Result<String> {
    let redo = match rest.trim() {
        "" => false,
        "redo" => true,
        other => bail!("undo: {other} is not an argument; try /undo or /undo redo"),
    };
    let (redone, lines) = chat.undo(redo).await?;
    if lines.is_empty() {
        let none = if redone {
            "redo: there is no undone file change to bring back."
        } else {
            "undo: no file change is recorded for this chat."
        };
        return Ok(format!("{none} {COVERAGE}"));
    }
    let head = if redone {
        "redo: bringing back the last turn's file changes"
    } else {
        "undo: putting back the files the last turn changed (/undo redo brings the changes back)"
    };
    Ok(format!("{head}\n{}\n{COVERAGE}", lines.join("\n")))
}
