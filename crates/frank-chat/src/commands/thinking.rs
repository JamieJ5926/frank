use std::sync::{Arc, Mutex, PoisonError};

use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::{ArgumentCompletions, AutocompleteItem};
use frank_types::ThinkingLevel;

use super::entries::{Command, CommandDef, Timing};
use crate::app::{Next, Ui};
use crate::cmd_model;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Thinking,
    timing: Timing::Immediate,
    name: "thinking",
    description: "Set thinking level",
    argument_hint: Some("<level>"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, thinking: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(thinking_completions(thinking))
}

/// `/thinking`: opens the level picker, or sets the named level.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    // The picker reads the cache notes the mirror carries, and a note is only true while the
    // last turn's cache is alive, so the mirror is asked for again instead of read stale.
    if let Err(error) = chat.refresh().await {
        ui.state.push_error(format!("{error:#}"));
        return Ok(Next::Idle);
    }
    let picker_max_visible = ui.look.picker_max_visible;
    cmd_model::thinking(chat, &mut ui.state, rest, picker_max_visible).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}

/// The thinking levels the current model supports, read by the `/thinking` completions on each
/// request. The chat sets them again after every model or level change.
#[derive(Clone, Default)]
pub struct ThinkingLevels(Arc<Mutex<Vec<ThinkingLevel>>>);

impl ThinkingLevels {
    pub fn new(levels: Vec<ThinkingLevel>) -> Self {
        Self(Arc::new(Mutex::new(levels)))
    }

    pub fn set(&self, levels: Vec<ThinkingLevel>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = levels;
    }

    fn get(&self) -> Vec<ThinkingLevel> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// pi `createFuzzyAutocompleteItems` (interactive-mode.ts@746d995:375-383) over the levels; each
/// item's value and label are the level's name.
fn thinking_completions(levels: ThinkingLevels) -> ArgumentCompletions {
    Arc::new(move |prefix: &str| {
        let levels = levels.get();
        let items: Vec<AutocompleteItem> =
            frank_tui::fuzzy_filter(levels.as_slice(), prefix, |level: &ThinkingLevel| {
                level.name()
            })
            .into_iter()
            .map(|level| AutocompleteItem {
                value: level.name().to_owned(),
                label: level.name().to_owned(),
                description: None,
                hint: None,
                directory: false,
            })
            .collect();
        (!items.is_empty()).then_some(items)
    })
}
