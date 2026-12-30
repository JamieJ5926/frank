//! The `/model` and `/thinking` commands and the pickers they open. Ported from pi-mono at 746d995:
//! `handleThinkingCommand` and `selectThinkingLevel` (interactive-mode.ts:5157-5182),
//! `handleModelCommand` (5203-5226), the selectors (5354-5388, model-selector.ts,
//! thinking-selector.ts) and `findExactModelReferenceMatch` (model-resolver.ts:88-118).

use std::path::Path;

use super::remote::RemoteChat as Chat;
use frank_ai::catalog::{self, SkippedRow};
use frank_runtime::runtime::setup::{ROOT_ROLE, Setup};
use frank_rpc::port::{ModelChoice, ModelCycle};
use frank_config::model_row;
use frank_fmt::token_format::format_tokens;
use frank_tui_chat::chat::SelectItem;
use frank_fmt::text::fill;
use frank_types::{Cost, Price, ThinkingLevel};

use super::commands::model::{model_selector, picker_search_text};
use super::state::{ChatState, Pick, PickRow};

pub(super) use frank_chat_state::cmd_model::{CURRENT_MARK, NOT_CURRENT_MARK};

/// `/model [term]`. A term that exactly names one row switches to it. Anything else, including no
/// term, opens the model picker with the term as its query.
pub async fn model(chat: &Chat, state: &mut ChatState, term: &str, max_visible: usize) {
    match exact_selector(chat, term) {
        Ok(Some(selector)) => {
            let old = format!("{}/{}", chat.provider(), chat.model_id());
            if switch_model(chat, state, &selector).await {
                record_chat_model(chat, &old, &selector);
            }
        }
        Err(error) => state.push_error(format!("{error:#}")),
        Ok(None) => {
            let models = match chat.available_models() {
                Ok(models) => models,
                Err(error) => {
                    state.push_error(format!("{error:#}"));
                    return;
                }
            };
            let (provider, id) = (chat.provider(), chat.model_id());
            let default = chat.default_model();
            let default = default
                .as_ref()
                .map(|(provider, id)| (provider.as_str(), id.as_str()));
            let items = model_items(&models, (&provider, &id), default, state.texts());
            let current = format!("{provider}/{id}");
            state.open_pick(Pick::Model, items, term.to_owned(), current, max_visible);
        }
    }
}

/// The `provider/id` selector the catalog row `term` names exactly, `None` when no single row does.
/// `/model NAME` in the chat and `frank session cmd` both resolve through this. The catalog leaves
/// skipped rows out, so a term that names no row by `provider/id` is asked of the rows the daemon
/// skipped: a skipped row's id is that row's reason, never another provider's row.
pub(crate) fn exact_selector(chat: &Chat, term: &str) -> anyhow::Result<Option<String>> {
    let choices = chat.catalog_models()?;
    let found = exact_model(&choices, term);
    let term = term.trim();
    let bare = found.map_or(term, |model| model.id.as_str());
    if !term.is_empty() && found.is_none_or(|model| model.id.to_lowercase() == term.to_lowercase()) {
        let skipped: Vec<SkippedRow> = chat
            .skipped_models()
            .into_iter()
            .map(|row| SkippedRow {
                path: row.path,
                index: row.index,
                provider: row.provider,
                id: row.id,
                reason: row.reason,
            })
            .collect();
        let keys = choices.iter().map(|model| (model.provider.as_str(), model.id.as_str()));
        if let Some(error) = catalog::skipped_model(keys, &skipped, bare) {
            return Err(error.into());
        }
    }
    Ok(found.map(model_selector))
}

/// `/thinking [level]`. A level, matched case-insensitively, sets it. No argument opens the
/// thinking picker.
pub async fn thinking(chat: &Chat, state: &mut ChatState, term: &str, max_visible: usize) {
    if let Some(why) = chat.outside_refusal() {
        state.push_error(why.to_owned());
        return;
    }
    let levels = chat.available_thinking_levels();
    if term.is_empty() {
        let current = chat.thinking().1;
        let items = thinking_items(&levels, current, &|level| chat.thinking_cache_note(level));
        state.open_pick(
            Pick::Thinking,
            items,
            String::new(),
            current.name().to_owned(),
            max_visible,
        );
        return;
    }
    let wanted = term.to_lowercase();
    // A reply that runs may have changed the model a moment ago, and the chat's model view lags behind it, so
    // the daemon clamps the level to the model it runs.
    let picked = if state.busy_elapsed().is_some() {
        ThinkingLevel::from_name(&wanted)
    } else {
        levels
            .iter()
            .copied()
            .find(|level| level.name() == wanted.as_str())
    };
    match picked {
        Some(level) => set_level(chat, state, level).await,
        None => {
            let names: Vec<&str> = levels.iter().map(|level| level.name()).collect();
            let refusal = fill(
                &state.texts().thinking_unknown,
                &[("term", term), ("levels", &names.join(", "))],
            );
            state.push_error(refusal);
        }
    }
}

/// Applies the row a picker chose: a `provider/id` switches the model, a level name sets the level.
pub async fn choose(chat: &Chat, state: &mut ChatState, pick: Pick, value: &str) {
    match pick {
        Pick::Model => {
            switch_model(chat, state, value).await;
        }
        Pick::Thinking => {
            if let Some(level) = ThinkingLevel::from_name(value) {
                set_level(chat, state, level).await;
            }
        }
        Pick::Profile => super::cmd_profile::switch(chat, state, value, false).await,
        Pick::Daemon => super::cmd_daemon::choose(chat, state, value).await,
        // The chat loop applies a `/theme` choice, because it rewrites the settings file.
        Pick::Session
        | Pick::Fork
        | Pick::Login
        | Pick::Theme
        | Pick::BranchSummary
        | Pick::History
        | Pick::Catchup => {}
    }
}

async fn switch_model(chat: &Chat, state: &mut ChatState, selector: &str) -> bool {
    match chat.set_model(selector).await {
        Ok((applied, warning)) => {
            if state.busy_elapsed().is_some() {
                let notice = fill(
                    &state.texts().saved_model_notice,
                    &[("model", applied.as_str())],
                );
                state.push_notice(notice);
            } else {
                let status = fill(&state.texts().model_status, &[("model", applied.as_str())]);
                state.push_notice(status);
            }
            if let Some(warning) = warning {
                state.push_warning(warning);
            }
            // The per-model level the picker saved restores on pick (oh-my-pi
            // `roleThinkingLevelForModel`, session/model-controls.ts).
            let saved = Setup::load(chat.trust_override())
                .ok()
                .and_then(|setup| setup.loaded.settings.thinking_levels.get(selector).cloned())
                .and_then(|name| ThinkingLevel::from_name(&name));
            if let Some(level) = saved {
                set_level(chat, state, level).await;
            }
            true
        }
        Err(error) => {
            state.push_error(format!("{error:#}"));
            false
        }
    }
}

/// Ctrl-P on a picker row: applies the pick, then writes it as the default a later session starts
/// from. The persist-on-pick path follows oh-my-pi's selector-controller: one confirmed pick
/// updates the live session and the settings row it came from.
pub async fn save_default(chat: &Chat, state: &mut ChatState, pick: Pick, value: &str) {
    match pick {
        Pick::Model => {
            if !switch_model(chat, state, value).await {
                return;
            }
            let (reasoning, level) = chat.thinking();
            let mut rows = vec![("modelRoles", ROOT_ROLE, Some(value))];
            if reasoning {
                rows.push(("thinkingLevels", value, Some(level.name())));
            }
            let who = frank_settings::who_user("chat-model", chat.session_id().as_deref());
            let written = Setup::load(chat.trust_override())
                .map_err(|error| format!("{error:#}"))
                .and_then(|setup| write_rows(&setup, &rows, &who));
            match written {
                Ok(()) => {
                    let model = value.rsplit_once('/').map_or(value, |(_, id)| id);
                    let notice = fill(
                        &state.texts().model_default_saved,
                        &[("model", model), ("role", ROOT_ROLE)],
                    );
                    state.push_notice(notice);
                }
                Err(error) => state.push_error(error),
            }
        }
        Pick::Thinking => {
            let Some(level) = ThinkingLevel::from_name(value) else {
                return;
            };
            set_level(chat, state, level).await;
            // The rows hold the level in effect, the clamp of the pick, so a later startup does
            // not re-ask a level the model then refuses.
            let (_, effective) = chat.thinking();
            let selector = format!("{}/{}", chat.provider(), chat.model_id());
            let rows = [
                ("thinkingLevels", selector.as_str(), Some(effective.name())),
                ("thinkingLevelsByRole", ROOT_ROLE, Some(effective.name())),
            ];
            let who = frank_settings::who_user("chat-model", chat.session_id().as_deref());
            let written = Setup::load(chat.trust_override())
                .map_err(|error| format!("{error:#}"))
                .and_then(|setup| write_rows(&setup, &rows, &who));
            match written {
                Ok(()) => {
                    let model = chat.model_id();
                    let notice = fill(
                        &state.texts().thinking_default_saved,
                        &[
                            ("level", effective.name()),
                            ("role", ROOT_ROLE),
                            ("model", model.as_str()),
                        ],
                    );
                    state.push_notice(notice);
                }
                Err(error) => state.push_error(error),
            }
        }
        _ => {}
    }
}

/// Records the chat's own model switch as a `chat-model` row in the settings change log. No
/// settings file changes, so other chats keep their model. A log failure warns and never undoes
/// the switch.
fn record_chat_model(chat: &Chat, old: &str, new: &str) {
    let who = frank_settings::who_user("chat-model", chat.session_id().as_deref());
    let recorded = Setup::load(chat.trust_override())
        .map_err(|error| format!("{error:#}"))
        .and_then(|setup| {
            frank_settings::changes::record_chat_model(&setup.agent_dir, old, new, &who)
                .map_err(|error| format!("{error:#}"))
        });
    if let Err(error) = recorded {
        eprintln!("warning: settings change not logged: {error}");
    }
}

/// Writes each row to the layer file that already sets it, else the global file — the same
/// per-row resolution `save_model_role` uses for `modelRoles.<role>` — backing each file up
/// before the first write, so a failed backup writes nothing. The rows go in one
/// `frank_settings::save_table_rows` call, which names `who` as their maker. `root` is
/// `frank_runtime::runtime::setup::ROOT_ROLE`, the main session's role.
fn write_rows(setup: &Setup, rows: &[(&str, &str, Option<&str>)], who: &str) -> Result<(), String> {
    let file_of = |id: &str, row: &str| {
        setup
            .loaded
            .source(&format!("{id}.{row}"))
            .unwrap_or(setup.global_file.as_path())
    };
    let mut backed: Vec<&Path> = Vec::new();
    for &(id, row, _) in rows {
        let file = file_of(id, row);
        if backed.contains(&file) {
            continue;
        }
        model_row::backup(file)?;
        backed.push(file);
    }
    let saved: Vec<(&Path, &str, &str, Option<&str>)> = rows
        .iter()
        .map(|&(id, row, value)| (file_of(id, row), id, row, value))
        .collect();
    frank_settings::save_table_rows(&saved, who).map_err(|error| format!("{error:#}"))
}

async fn set_level(chat: &Chat, state: &mut ChatState, level: ThinkingLevel) {
    if let Some(note) = chat.thinking_cache_note(level) {
        state.push_warning(note);
    }
    match chat.set_thinking_level(level).await {
        Ok((applied, notice)) => {
            if let Some(notice) = notice {
                state.push_warning(notice);
            }
            if state.busy_elapsed().is_some() {
                let saved = fill(
                    &state.texts().saved_level_notice,
                    &[("level", applied.name())],
                );
                state.push_notice(saved);
            } else {
                let status = fill(&state.texts().thinking_status, &[("level", applied.name())]);
                state.push_notice(status);
            }
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// Lands the model-cycle RPC the cycle keys started beside the loop: the switched status and
/// warning, the one-scoped or one-available notice, or the error row.
pub(super) fn model_cycle_landed(
    chat: &Chat,
    state: &mut ChatState,
    joined: Result<anyhow::Result<ModelCycle>, tokio::task::JoinError>,
) {
    state.model_job = None;
    match joined.map_err(anyhow::Error::from).and_then(|landed| landed) {
        Ok(ModelCycle::Switched { warning }) => {
            let status = model_status(chat, state.texts());
            state.push_notice(status);
            if let Some(warning) = warning {
                state.push_warning(warning);
            }
        }
        Ok(ModelCycle::OneScoped) => {
            let notice = state.texts().model_cycle_one_scoped.clone();
            state.push_notice(notice);
        }
        Ok(ModelCycle::OneAvailable) => {
            let notice = state.texts().model_cycle_one_available.clone();
            state.push_notice(notice);
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// Lands the thinking-cycle RPC the cycle key started beside the loop: the new level's status,
/// the unsupported notice when the model has none, or the error row.
pub(super) fn thinking_cycle_landed(
    state: &mut ChatState,
    joined: Result<anyhow::Result<Option<ThinkingLevel>>, tokio::task::JoinError>,
) {
    state.thinking_job = None;
    match joined.map_err(anyhow::Error::from).and_then(|landed| landed) {
        Ok(Some(level)) => {
            let status = fill(&state.texts().thinking_status, &[("level", level.name())]);
            state.push_notice(status);
        }
        Ok(None) => {
            let notice = state.texts().thinking_unsupported.clone();
            state.push_notice(notice);
        }
        Err(error) => state.push_error(format!("{error:#}")),
    }
}

/// The `app.thinking.toggle` key's status line.
pub(super) fn thinking_blocks_notice(
    hidden: bool,
    texts: &frank_theme::chat_theme::Look,
) -> String {
    if hidden {
        texts.thinking_blocks_hidden.clone()
    } else {
        texts.thinking_blocks_shown.clone()
    }
}

/// `Model: <id>`, with ` (thinking: <level>)` when the model reasons and the level is not `off`.
fn model_status(chat: &Chat, texts: &frank_theme::chat_theme::Look) -> String {
    let (reasoning, level) = chat.thinking();
    let mut text = fill(&texts.model_status, &[("model", chat.model_id().as_str())]);
    if reasoning && level != ThinkingLevel::Off {
        text.push_str(&fill(
            &texts.model_thinking_suffix,
            &[("level", level.name())],
        ));
    }
    text
}

/// A catalog price in nano-USD per million tokens, shown with `Cost`'s exact USD text (`$3`,
/// `$0.25`). A missing rate shows the footer's `costUnknownText`.
fn per_million(price: Option<Price>, unknown: &str) -> String {
    price.map_or_else(|| unknown.to_owned(), |price| Cost(price.0).to_string())
}

/// The model picker's rows, ordered as pi's `sortModels` (model-selector.ts@746d995) with the
/// display name where pi sorts by id: the current row first, the default row second, then by
/// provider, then by display name, then by id. Each reads
/// `✓ id [provider] · current · default` with a dim context-window column, and is valued by its
/// `provider/id`. The mark and the current badge go on the row whose provider and id both match
/// the current model; the default badge goes on the settings' default row, which can be a
/// different one.
fn model_items(
    models: &[ModelChoice],
    current: (&str, &str),
    default: Option<(&str, &str)>,
    texts: &frank_theme::chat_theme::Look,
) -> Vec<PickRow> {
    let is =
        |model: &ModelChoice, pair: (&str, &str)| model.provider == pair.0 && model.id == pair.1;
    let mut sorted: Vec<&ModelChoice> = models.iter().collect();
    sorted.sort_by(|a, b| {
        let rank = |model: &ModelChoice| {
            if is(model, current) {
                0
            } else if default.is_some_and(|pair| is(model, pair)) {
                1
            } else {
                2
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.provider.to_lowercase().cmp(&b.provider.to_lowercase()))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
    });
    sorted
        .into_iter()
        .map(|model| {
            let is_default = default.is_some_and(|pair| is(model, pair));
            let is_current = is(model, current);
            let window = (model.window_tokens > 0).then(|| {
                fill(
                    &texts.model_window_format,
                    &[(
                        "window",
                        format_tokens(
                            model.window_tokens,
                            &frank_theme::chat_theme::task_token_format(texts),
                        )
                        .as_str(),
                    )],
                )
            });
            let cost = (model.cost.input.is_some() || model.cost.output.is_some()).then(|| {
                fill(
                    &texts.model_cost_format,
                    &[
                        (
                            "input",
                            per_million(model.cost.input, &texts.cost_unknown_text).as_str(),
                        ),
                        (
                            "output",
                            per_million(model.cost.output, &texts.cost_unknown_text).as_str(),
                        ),
                    ],
                )
            });
            let badges = [
                is_current.then_some(texts.model_current_badge.as_str()),
                is_default.then_some(texts.model_default_badge.as_str()),
            ]
            .into_iter()
            .flatten()
            .map(|badge| badge.trim_matches(|c: char| c.is_whitespace() || c == '·'))
            .chain(window.as_deref())
            .chain(
                model
                    .reasoning
                    .then_some(texts.model_reasoning_badge.as_str()),
            )
            .chain(cost.as_deref())
            .collect::<Vec<_>>()
            .join(" · ");
            PickRow {
                item: SelectItem {
                    hint: None,
                    directory: false,
                    value: model_selector(model),
                    label: format!("{}{} [{}]", mark(is_current), model.id, model.provider),
                    description: (!badges.is_empty()).then_some(badges),
                },
                search: format!(
                    "{}{}",
                    picker_search_text(model),
                    if is_default { " default" } else { "" }
                ),
                default: is_default,
                current: is_current,
            }
        })
        .collect()
}

/// The thinking picker's rows: `✓ level` on the current level, each valued by its name. A level
/// whose change rewrites the prompt cache carries the cost in its hint row.
fn thinking_items(
    levels: &[ThinkingLevel],
    current: ThinkingLevel,
    note: &dyn Fn(ThinkingLevel) -> Option<String>,
) -> Vec<PickRow> {
    levels
        .iter()
        .map(|&level| PickRow {
            item: SelectItem {
                hint: note(level),
                directory: false,
                value: level.name().to_owned(),
                label: format!("{}{}", mark(level == current), level.name()),
                description: None,
            },
            search: format!("{} {}", level.name(), level_description(level)),
            default: false,
            current: false,
        })
        .collect()
}

/// pi's thinking-selector description for `level` (thinking-selector.ts `LEVEL_DESCRIPTIONS`). The
/// picker does not draw it, but the query matches it, as pi's filter does.
fn level_description(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "No reasoning",
        ThinkingLevel::Minimal => "Very brief reasoning (~1k tokens)",
        ThinkingLevel::Low => "Light reasoning (~2k tokens)",
        ThinkingLevel::Medium => "Moderate reasoning (~8k tokens)",
        ThinkingLevel::High => "Deep reasoning (~16k tokens)",
        ThinkingLevel::Xhigh => "Extra-high reasoning (~32k tokens)",
        ThinkingLevel::Max => "Maximum reasoning",
    }
}

fn mark(current: bool) -> &'static str {
    if current {
        CURRENT_MARK
    } else {
        NOT_CURRENT_MARK
    }
}

/// pi `findExactModelReferenceMatch` (model-resolver.ts@746d995). A `provider/id` that names one
/// row wins; then `provider` and `id` split at the first `/`; then a bare id. A tier that names
/// several rows gives up, so an ambiguous term matches nothing.
fn exact_model<'a>(models: &'a [ModelChoice], term: &str) -> Option<&'a ModelChoice> {
    let term = term.trim();
    if term.is_empty() {
        return None;
    }
    let lower = term.to_lowercase();
    let canonical = rows(models, |model| {
        model_selector(model).to_lowercase() == lower
    });
    if !canonical.is_empty() {
        return sole(canonical);
    }
    if let Some((provider, id)) = term.split_once('/') {
        let (provider, id) = (provider.trim().to_lowercase(), id.trim().to_lowercase());
        if !provider.is_empty() && !id.is_empty() {
            let split = rows(models, |model| {
                model.provider.to_lowercase() == provider && model.id.to_lowercase() == id
            });
            if !split.is_empty() {
                return sole(split);
            }
        }
    }
    sole(rows(models, |model| model.id.to_lowercase() == lower))
}

fn rows(models: &[ModelChoice], keep: impl Fn(&ModelChoice) -> bool) -> Vec<&ModelChoice> {
    models.iter().filter(|model| keep(model)).collect()
}

fn sole(rows: Vec<&ModelChoice>) -> Option<&ModelChoice> {
    match rows.as_slice() {
        &[only] => Some(only),
        _ => None,
    }
}
