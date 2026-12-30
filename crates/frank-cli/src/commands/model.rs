//! `frank model list|show|set`: the catalog's rows; `list` and `show` skip a bad `models.toml` row and say so, while `set` writes one `modelRoles` row after the strict checks.

use std::path::Path;
use std::process::ExitCode;

use frank_ai::catalog::{self, ModelRow};
use frank_runtime::runtime::setup::Setup;
use frank_settings::task_reviewers;
use serde_json::{Value, json};

use super::role_write::{self, Refusal};
use crate::role_args::ModelCmd;

pub(crate) fn run(cmd: &ModelCmd, trust_override: Option<bool>) -> ExitCode {
    match cmd {
        ModelCmd::Unknown(words) => {
            let word = words.first().map_or("", String::as_str);
            eprintln!("frank: `{word}` is not a model command; use `frank model show {word}` for one model, or `frank model list`");
            ExitCode::from(2)
        }
        ModelCmd::List { json } => with_setup(trust_override, |setup| list(&setup.agent_dir, *json)),
        ModelCmd::Show { id, json } => with_setup(trust_override, |setup| show(setup, id, *json)),
        ModelCmd::Set { role, id } => with_setup(trust_override, |setup| {
            super::config_validate::validate_model_value(setup, id, true)
                .map_err(Refusal::Invalid)?;
            super::config::set_model_role(role, id, trust_override).map_err(Refusal::Invalid)
        }),
        ModelCmd::Replace { old, new, dry_run } => {
            let opts = role_write::Opts {
                dry_run: *dry_run,
                json: false,
            };
            let result = role_write::load_quiet(trust_override)
                .and_then(|setup| role_write::replace(&setup, old, new, opts, trust_override));
            role_write::finish(opts, result)
        }
    }
}

fn with_setup(
    trust_override: Option<bool>,
    body: impl FnOnce(&Setup) -> Result<(), Refusal>,
) -> ExitCode {
    let result = role_write::load(trust_override).and_then(|setup| body(&setup));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(refusal) => role_write::report_refusal(&refusal),
    }
}

fn list(agent_dir: &Path, json: bool) -> Result<(), Refusal> {
    let rows = load(agent_dir)?.rows;
    if json {
        let values: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "id": row.model.key().to_string(),
                    "provider": row.model.provider,
                    "contextWindow": row.model.context_window,
                    "cost": cost_value(row),
                })
            })
            .collect();
        println!("{}", Value::Array(values));
        return Ok(());
    }
    for row in &rows {
        println!(
            "{}\t{}\t{}\t{}",
            row.model.key(),
            row.model.provider,
            row.model
                .context_window
                .map_or("-".to_owned(), |window| window.to_string()),
            cost_value(row)
        );
    }
    Ok(())
}

/// The catalog with one stderr warning for each skipped `models.toml` row.
fn load(agent_dir: &Path) -> Result<catalog::Loaded, Refusal> {
    let loaded = catalog::load_lenient(agent_dir)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    loaded.warn();
    Ok(loaded)
}

fn show(setup: &Setup, id: &str, json: bool) -> Result<(), Refusal> {
    if let Some(error) = task_reviewers::model_level_error(id) {
        return Err(Refusal::Invalid(error));
    }
    let (id, _) = task_reviewers::split_model_level(id);
    let row = load(&setup.agent_dir)?
        .find(id)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let model = &row.model;
    let mut levels: Vec<&str> = model
        .thinking_level_map
        .as_ref()
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default();
    levels.sort_unstable();
    if json {
        let value = json!({
            "provider": model.provider,
            "id": model.id,
            "contextWindow": model.context_window,
            "maxTokens": model.max_tokens,
            "reasoning": model.reasoning,
            "thinkingLevelMap": model.thinking_level_map.as_ref().map(|map| map.keys().collect::<Vec<_>>()),
            "cost": cost_value(&row),
        });
        println!("{value}");
        return Ok(());
    }
    let dash = |value: Option<u32>| value.map_or("-".to_owned(), |number| number.to_string());
    println!("provider: {}", model.provider);
    println!("id: {}", model.id);
    println!("contextWindow: {}", dash(model.context_window));
    println!("maxTokens: {}", dash(model.max_tokens));
    println!("reasoning: {}", model.reasoning);
    let listed = if levels.is_empty() {
        "-".to_owned()
    } else {
        levels.join(", ")
    };
    println!("thinkingLevelMap: {listed}");
    println!("cost: {}", cost_value(&row));
    Ok(())
}

/// The row's input and output prices as the catalog states them; `null` for a side it does not set.
fn cost_value(row: &ModelRow) -> Value {
    json!({
        "input": row.model.cost.rates.input,
        "output": row.model.cost.rates.output,
    })
}
