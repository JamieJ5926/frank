use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Next;

pub(super) const DEFS: &[CommandDef] = &[
    CommandDef {
        command: Command::Quit,
        timing: Timing::Leaves,
        name: "quit",
        description: "Quit Frank",
        argument_hint: None,
        arguments: no_arguments,
    },
];

/// `/quit`: ends the chat. Nothing else runs, so the model view is not synced.
pub(in crate) fn run() -> Result<Next> {
    Ok(Next::Quit)
}
