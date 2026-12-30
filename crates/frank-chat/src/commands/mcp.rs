use std::sync::Arc;

use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::Ui;
use crate::cmd_info;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Mcp,
    timing: Timing::Immediate,
    name: "mcp",
    description: "List MCP servers: state and tools; \"/mcp reload\" reloads them",
    argument_hint: Some("reload"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&["reload"]))
}

/// `/mcp`: opens the MCP server report.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    ui.start_info(chat, cmd_info::Info::Mcp);
    true
}
