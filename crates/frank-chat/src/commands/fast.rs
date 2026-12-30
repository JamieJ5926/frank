use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Fast,
    timing: Timing::Immediate,
    name: "fast",
    description: "Turn fast mode on or off for the main model's requests",
    argument_hint: Some("[on|off|status]"),
    arguments: no_arguments,
}];

/// `/fast [on|off|status]`: sets fast mode, or prints its state when no argument or `status` is given.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    let on = match rest {
        "on" => true,
        "off" => false,
        "" | "status" => {
            let state = if chat.fast_on() { "on" } else { "off" };
            ui.state.push_notice(format!("Fast mode is {state}"));
            return Ok(Next::Idle);
        }
        other => {
            ui.state
                .push_error(format!("usage: /fast [on|off|status], not {other}"));
            return Ok(Next::Idle);
        }
    };
    match chat.set_fast(on).await {
        Ok(()) if ui.state.busy_elapsed().is_some() => {
            let texts = ui.state.texts();
            let notice = if on {
                texts.saved_fast_on_notice.clone()
            } else {
                texts.saved_fast_off_notice.clone()
            };
            ui.state.push_notice(notice);
        }
        Ok(()) => {
            let texts = ui.state.texts();
            let notice = if on {
                texts.fast_on_notice.clone()
            } else {
                texts.fast_off_notice.clone()
            };
            ui.state.push_notice(notice);
        }
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
