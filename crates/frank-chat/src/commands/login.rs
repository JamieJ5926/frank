use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_info;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_commands::login;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Login,
    timing: Timing::Immediate,
    name: "login",
    description: "Sign in to a provider",
    argument_hint: Some("[provider]"),
    arguments: no_arguments,
}];

/// `/login [provider]`: a catalog provider's id starts what choosing its row starts. Any other text
/// opens the picker with that text as its filter.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    let max_visible = ui.look.picker_max_visible;
    let name = rest.trim().to_lowercase();
    match login::sign_in_rows(chat.trust_override()) {
        Ok((rows, warnings)) => {
            for warning in warnings {
                ui.state.push_notice(format!("frank: {warning}"));
            }
            match rows.iter().find(|row| row.auth.is_some() && row.id == name) {
                Some(row) => {
                    if let Some(info) = cmd_info::choose_login(ui.agent_dir, &mut ui.state, &row.id) {
                        ui.start_info(chat, info);
                    }
                }
                None => cmd_info::open_login_picker(&mut ui.state, rest, max_visible, &rows),
            }
        }
        Err(error) => ui.state.push_error(format!("login failed: {error:#}")),
    }
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
