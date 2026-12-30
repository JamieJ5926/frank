use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Issue,
    timing: Timing::Immediate,
    name: "issue",
    description: "Ask a side question shown as a card in the panel.issueShape placement",
    argument_hint: Some("<question>"),
    arguments: no_arguments,
}];

/// `/issue <question>`: asks a side question, shown in the `panel.issueShape` placement.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    ui.start_issue(chat, rest).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
