use std::sync::Arc;

use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_tui::autocomplete::{ArgumentCompletions, AutocompleteItem};

use super::entries::{Command, CommandDef, Timing};
use super::thinking::ThinkingLevels;
use crate::app::{Next, Ui};
use crate::cmd_model;
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Model,
    timing: Timing::Immediate,
    name: "model",
    description: "Select model (opens selector UI)",
    argument_hint: Some("<provider/model>"),
    arguments,
}];

fn arguments(models: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(model_completions(models))
}

/// `/model`: opens the model selector, or switches to the named model.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, rest: &str) -> Result<Next> {
    let picker_max_visible = ui.look.picker_max_visible;
    cmd_model::model(chat, &mut ui.state, rest, picker_max_visible).await;
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}

/// The `provider/id` a model is selected by. It is the value of its completion and of its picker row.
pub(in crate) fn model_selector(model: &ModelChoice) -> String {
    format!("{}/{}", model.provider, model.id)
}

/// pi `getModelSearchText` (model-search.ts@746d995): the text the `/model ` argument list filters
/// on, so the display name is searchable.
fn model_search_text(model: &ModelChoice) -> String {
    format!(
        "{id} {provider} {provider}/{id} {provider} {id} {name}",
        id = model.id,
        provider = model.provider,
        name = model.name
    )
}

/// pi `getModelSelectorSearchText` (model-search.ts@746d995): the text the model picker filters on.
/// The bare id stays out of the leading position so a `provider/id` query ranks above proxy ids.
pub(in crate) fn picker_search_text(model: &ModelChoice) -> String {
    format!(
        "{provider} {provider}/{id} {provider} {id} {name}",
        id = model.id,
        provider = model.provider,
        name = model.name
    )
}

/// pi `createFuzzyAutocompleteItems` (interactive-mode.ts@746d995:375-383) over the models. The fuzzy
/// filter runs on `getModelSearchText`; each item is labelled by id and described by provider. No
/// match is `None`, as pi's `null`.
fn model_completions(models: Arc<Vec<ModelChoice>>) -> ArgumentCompletions {
    Arc::new(move |prefix: &str| {
        let items: Vec<AutocompleteItem> =
            frank_tui::fuzzy_filter(models.as_slice(), prefix, model_search_text)
                .into_iter()
                .map(|model| AutocompleteItem {
                    value: model_selector(&model),
                    label: model.id,
                    description: Some(model.provider),
                    hint: None,
                    directory: false,
                })
                .collect();
        (!items.is_empty()).then_some(items)
    })
}
