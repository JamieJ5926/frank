use anyhow::Result;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Compact,
    timing: Timing::StopsReply {
        why: "rewrites the session as a summary, which needs the reply stopped",
    },
    name: "compact",
    description: "Manually compact the session context",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/compact [instructions]`: compacts the session context. A quit during the run ends the chat.
pub(in crate) async fn run(
    ui: &mut Ui<'_>,
    chat: &Chat,
    rest: &str,
    keys: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Next> {
    if ui.compact(chat, rest, keys).await? == Next::Quit {
        return Ok(Next::Quit);
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
