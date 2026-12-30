use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

// runtime/chat.rs install
pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Plan,
    timing: Timing::Immediate,
    name: "plan",
    description: "Turn plan mode on or off: read-only tools plus the plan instruction",
    argument_hint: Some("[on|off]"),
    arguments: no_arguments,
}];

/// `/plan [on|off]`: sets plan mode, read-only tools plus the plan instruction, or toggles it with no argument.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    let on = match rest.trim() {
        "" => !chat.plan_on(),
        "on" => true,
        "off" => false,
        _ => {
            ui.state.push_error("Usage: /plan [on|off]".to_owned());
            return Ok(Next::Idle);
        }
    };
    match chat.set_plan(on).await {
        Ok(applied) => {
            let notice = if applied {
                let plan = &ui.app.text_table.tui.plan;
                if on {
                    plan.on_notice.clone()
                } else {
                    plan.off_notice.clone()
                }
            } else if on {
                ui.state.texts().saved_plan_on_notice.clone()
            } else {
                ui.state.texts().saved_plan_off_notice.clone()
            };
            ui.state.push_notice(notice);
        }
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
