use anyhow::Result;

use super::entries::{Command, CommandDef, Timing};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Export,
    timing: Timing::Immediate,
    name: "export",
    description: "Export session (HTML default, or specify path: .html/.jsonl)",
    argument_hint: Some("[path]"),
    arguments: super::entries::no_arguments,
}];

/// `/export [path]`: writes the session as HTML by default, or as JSONL when the path ends in `.jsonl`.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    cmd_session::export(chat, &mut ui.state, rest).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
