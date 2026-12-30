use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

// runtime/chat.rs install
pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Vibe,
    timing: Timing::Immediate,
    name: "vibe",
    description: "Toggle director mode for background workers",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/vibe`: toggles director mode for background workers.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    let on = !chat.vibe_on();
    match chat.set_vibe(on).await {
        Ok(applied) => {
            let texts = ui.state.texts();
            let notice = match (applied, on) {
                (true, true) => "Vibe mode on".to_owned(),
                (true, false) => "Vibe mode off".to_owned(),
                (false, true) => texts.saved_vibe_on_notice.clone(),
                (false, false) => texts.saved_vibe_off_notice.clone(),
            };
            ui.state.push_notice(notice);
        }
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
