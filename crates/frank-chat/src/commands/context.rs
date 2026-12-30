use anyhow::Result;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_context;
use frank_chat_state::look_map;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Context,
    timing: Timing::Immediate,
    name: "context",
    description: "Show what the next request carries: prompt blocks, tools and history with their sizes",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/context`: shows what the next request carries, with the footer's token format.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat) -> Result<Next> {
    let tokens = look_map::footer_token_format(&ui.look.footer);
    cmd_context::context(
        chat,
        &mut ui.state,
        &tokens,
        ui.look.theme.footer.prefill_floor_ms,
        ui.look.theme.footer.decode_floor_ms,
    )
    .await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}
