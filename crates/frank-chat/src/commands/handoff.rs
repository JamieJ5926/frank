use std::pin::pin;

use anyhow::Result;
use frank_rpc::port::CompactError;
use frank_rpc::protocol::RpcHandoff;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Hold, Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Handoff,
    timing: Timing::Queues {
        why: "it rewrites the transcript in place with the handoff summary, so it waits for the reply to finish",
    },
    name: "handoff",
    description: "Write a handoff note file, print its path and token count, and compact this session in place",
    argument_hint: Some("[focus]"),
    arguments: no_arguments,
}];

/// The notice for a handoff that wrote its note and compacted the session.
pub(super) fn notice(out: &RpcHandoff) -> String {
    format!(
        "Handoff note written: {} ({} tokens). This session is compacted in place; the next new session started in this project loads the note.",
        out.note_path, out.note_tokens
    )
}

/// The error row for a handoff that made no note.
pub(super) fn failure(err: CompactError) -> String {
    match err {
        CompactError::Cancelled => "Handoff cancelled".to_owned(),
        CompactError::Nothing(_) => "Handoff failed: Nothing to hand off".to_owned(),
        CompactError::Already => "Handoff failed: Already handed off".to_owned(),
        CompactError::Failed(reason) => format!("Handoff failed: {reason}"),
    }
}

/// `/handoff [focus]`: writes a handoff note and compacts the session in place, drawing and
/// handling keys until it ends. Interrupt cancels it.
pub(in crate) async fn run(
    ui: &mut Ui<'_>,
    chat: &Chat,
    rest: &str,
    keys: &mut mpsc::UnboundedReceiver<Event>,
) -> Result<Next> {
    let token = ui.cancel.child_token();
    let mut run = pin!(chat.handoff((!rest.trim().is_empty()).then_some(rest.trim()), &token));
    let Some((result, refused)) = ui
        .await_run(chat, &token, &mut run, keys, Hold::Compacting)
        .await?
    else {
        return Ok(Next::Quit);
    };
    match result {
        Ok(out) => {
            ui.state.note_compactions(&chat.control_entries());
            ui.state.replace_history_with_floor(
                &chat.history(),
                None,
                chat.earlier_messages(),
                crate::cmd_session::local_message_floor(chat),
                chat.history_round(),
            );
            ui.state.clear_measured_context();
            ui.state.push_notice(notice(&out));
        }
        Err(error) => {
            ui.restore_held();
            ui.state.push_error(failure(error));
        }
    }
    ui.repush_refusal(refused);
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
