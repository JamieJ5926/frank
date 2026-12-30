use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_state::hub_view;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Agents,
    timing: Timing::Immediate,
    name: "agents",
    description: "List the agents and what each is doing",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/agents`: the roster the hub's `list` op returns.
pub(in crate) fn run(ui: &mut Ui<'_>, _chat: &Chat, _rest: &str) -> bool {
    match frank_tools_lanes::msg::shared() {
        Some(hub) => ui.state.push_notice(hub_view::presence_table(&hub)),
        None => {
            let off = ui.state.texts().hub_off.clone();
            ui.state.push_notice(off);
        }
    }
    true
}
