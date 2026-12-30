use std::sync::Arc;

use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Plugin,
    timing: Timing::Immediate,
    name: "plugin",
    description: "List plugins; \"/plugin add <path|git-url>\" installs one; \"/plugin remove <name>\" removes one",
    argument_hint: Some("add | remove"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&["add", "remove"]))
}

/// `/plugin` runs one verb: `"/plugin"` lists, `"/plugin add ..."` installs, `"/plugin remove ..."` removes.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    let text = frank_admin::plugin::text(chat.trust_override(), rest);
    ui.state.push_notice(text);
    true
}
