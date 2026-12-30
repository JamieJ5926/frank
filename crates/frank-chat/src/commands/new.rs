use std::pin::pin;

use anyhow::Result;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Hold, Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[
    CommandDef {
        command: Command::New,
        timing: Timing::StopsReply {
            why: "a new session replaces the session the reply runs in, so the reply stops first",
        },
        name: "new",
        description: "Start a new session",
        argument_hint: None,
        arguments: no_arguments,
    },
    CommandDef {
        command: Command::New,
        timing: Timing::StopsReply {
            why: "a new session replaces the session the reply runs in, so the reply stops first",
        },
        name: "clear",
        description: "Start a new session (same as /new)",
        argument_hint: None,
        arguments: no_arguments,
    },
];

/// `/new` and `/clear`: starts a new session, cancellable while the new session starts.
pub(in crate) async fn run(
    ui: &mut Ui<'_>,
    chat: &Chat,
    keys: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Next> {
    cmd_session::new_starting(&mut ui.state);
    let token = ui.cancel.child_token();
    let mut run = pin!(chat.new_session());
    let Some((result, _)) = ui
        .await_run(chat, &token, &mut run, keys, Hold::Run)
        .await?
    else {
        return Ok(Next::Quit);
    };
    cmd_session::new_finished(chat, &mut ui.state, result);
    ui.settle_extensions(chat);
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
