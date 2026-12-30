use std::sync::Arc;

use frank_rpc::port::ModelChoice;
use frank_runtime::runtime::setup::Setup;
use frank_settings::memory::MemorySettings;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Memory,
    timing: Timing::Immediate,
    name: "memory",
    description: "Show, search, edit or delete stored memories, and the block the next prompt injects",
    argument_hint: Some("list|search|edit|delete|inject|consolidate <argument>"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(frank_memory::memory::command::SUBCOMMANDS))
}

/// `/memory <subcommand>`: runs the memory command against the loaded setup.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> bool {
    match Setup::load(chat.trust_override()) {
        Ok(setup) => match frank_memory::memory::command::run(
            &setup.agent_dir,
            &|| {
                let texts = frank_runtime::prompt::PromptTexts::load(&setup.agent_dir, setup.seed())?;
                Ok(frank_memory::memory::MemoryTexts {
                    guidance: texts.get(frank_runtime::prompt::Text::MemoryGuidance).to_owned(),
                    extract_system: texts.get(frank_runtime::prompt::Text::MemoryExtractSystem).to_owned(),
                    extract_input: texts.get(frank_runtime::prompt::Text::MemoryExtractInput).to_owned(),
                })
            },
            setup.loaded.settings.get::<MemorySettings>(),
            &setup.cwd,
            rest,
        ) {
            Ok(text) => ui.state.push_notice(text),
            Err(error) => ui.state.push_error(format!("{error:#}")),
        },
        Err(error) => ui.state.push_error(format!("{error:#}")),
    }
    true
}
