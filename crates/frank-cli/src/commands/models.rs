//! `frank config models add|edit|price|rm|show`: the `[[models]]` rows of `models.toml`.
//! A write builds the candidate text, loads it and checks the `modelSets` against it, then backs the
//! file up and writes it. A dry run runs the same checks and writes nothing. Exit 2 is bad input,
//! exit 3 a row or file that does not validate.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use frank_ai::catalog::{self, ModelRow};
use frank_commands::accounts;
use frank_config::model_verbs::{self, Change, Edited};
use frank_runtime::runtime::setup::Setup;
use serde_json::json;

use crate::args::ModelsCmd;
use super::models_fields::{
    check_fields, parse_set, parse_thinking_map, priced, split_argv, string_array,
};

/// Why a verb stopped: exit 2 for bad input, exit 3 for a row that does not validate or a file
/// that does not load.
pub(super) enum Refusal {
    Input(String),
    Invalid(String),
}

fn invalid<E: std::fmt::Display>(error: E) -> Refusal {
    Refusal::Invalid(format!("{error:#}"))
}

#[derive(Clone, Copy)]
struct Opts {
    dry_run: bool,
    json: bool,
}

/// The row a `rm` takes out: its text, kept at `snapshot` before the write.
struct Removal {
    snapshot: PathBuf,
    text: String,
    provider: String,
    id: String,
}

pub(crate) fn run_models(cmd: &ModelsCmd, trust_override: Option<bool>) -> ExitCode {
    finish(models(cmd, trust_override))
}

fn finish(result: Result<(), Refusal>) -> ExitCode {
    // Written to the stream, not `eprintln!`, which panics when a hung-up tty refuses it.
    let (message, code) = match result {
        Ok(()) => return ExitCode::SUCCESS,
        Err(Refusal::Input(message)) => (message, 2),
        Err(Refusal::Invalid(message)) => (message, 3),
    };
    let _ = writeln!(std::io::stderr(), "frank: {message}");
    ExitCode::from(code)
}

fn load(trust_override: Option<bool>) -> Result<Setup, Refusal> {
    Setup::load(trust_override).map_err(invalid)
}

fn models(cmd: &ModelsCmd, trust_override: Option<bool>) -> Result<(), Refusal> {
    let setup = load(trust_override)?;
    let path = setup.agent_dir.join(catalog::USER_MODELS_FILE);
    let _lock = match cmd {
        ModelsCmd::Show { .. }
        | ModelsCmd::Add { dry_run: true, .. }
        | ModelsCmd::Edit { dry_run: true, .. }
        | ModelsCmd::Price { dry_run: true, .. }
        | ModelsCmd::Rm { dry_run: true, .. } => None,
        _ => Some(model_verbs::lock(&path).map_err(Refusal::Invalid)?),
    };
    let old = model_verbs::read(&path).map_err(Refusal::Invalid)?;
    let rows = catalog::rows_with_models(&setup.agent_dir, Some(&old)).map_err(invalid)?;
    match cmd {
        ModelsCmd::Show { id, provider, json } => show(id, provider.as_deref(), *json, trust_override),
        ModelsCmd::Add {
            id,
            provider,
            name,
            api,
            base_url,
            context,
            max_tokens,
            reasoning,
            thinking_map,
            credential_command,
            input_price,
            output_price,
            cache_read_price,
            cache_write_price,
            dry_run,
            json,
        } => {
            let opts = Opts {
                dry_run: *dry_run,
                json: *json,
            };
            let known = match accounts::home_dir() {
                Ok(home) => accounts::provider_entries(&setup.agent_dir, &home)
                    .map_err(invalid)?
                    .0
                    .into_iter()
                    .map(|entry| entry.row)
                    .collect(),
                Err(_) => catalog::providers(&setup.agent_dir).map_err(invalid)?,
            };
            let Some(provider_row) = known.iter().find(|row| row.id == *provider) else {
                let ids: Vec<&str> = known.iter().map(|row| row.id.as_str()).collect();
                return Err(Refusal::Input(format!(
                    "unknown provider `{provider}`; known providers: {}",
                    ids.join(", ")
                )));
            };
            let Some(api) = api.clone().or_else(|| provider_row.api.clone()) else {
                return Err(Refusal::Input(format!(
                    "provider `{provider}` names no api; pass --api"
                )));
            };
            let Some(base_url) = base_url.clone().or_else(|| provider_row.base_url.clone()) else {
                return Err(Refusal::Input(format!(
                    "provider `{provider}` names no baseUrl; pass --base-url"
                )));
            };
            if rows
                .iter()
                .any(|row| row.model.provider == *provider && row.model.id == *id)
            {
                return Err(Refusal::Input(format!(
                    "{provider}/{id} is already a model; use frank config models edit"
                )));
            }
            let mut row = toml::Table::new();
            row.insert("id".to_owned(), toml::Value::String(id.clone()));
            row.insert("provider".to_owned(), toml::Value::String(provider.clone()));
            row.insert("api".to_owned(), toml::Value::String(api));
            row.insert("baseUrl".to_owned(), toml::Value::String(base_url));
            // Text input: the modality every shipped chat row takes; `edit --set input=...` changes it.
            row.insert(
                "input".to_owned(),
                toml::Value::Array(vec![toml::Value::String("text".to_owned())]),
            );
            // The loader needs a display name; without `--name` the id serves.
            row.insert(
                "name".to_owned(),
                toml::Value::String(name.clone().unwrap_or_else(|| id.clone())),
            );
            if let Some(context) = context {
                row.insert(
                    "contextWindow".to_owned(),
                    toml::Value::Integer(i64::from(*context)),
                );
            }
            if let Some(max_tokens) = max_tokens {
                row.insert(
                    "maxTokens".to_owned(),
                    toml::Value::Integer(i64::from(*max_tokens)),
                );
            }
            if *reasoning {
                row.insert("reasoning".to_owned(), toml::Value::Boolean(true));
            }
            let levels = match thinking_map {
                Some(text) => parse_thinking_map(text)?,
                None => Vec::new(),
            };
            if !levels.is_empty() {
                let table: toml::Table = levels
                    .iter()
                    .map(|(level, value)| (level.clone(), toml::Value::String(value.clone())))
                    .collect();
                row.insert("thinkingLevelMap".to_owned(), toml::Value::Table(table));
            }
            if *reasoning && !levels.iter().any(|(level, _)| level == "max") {
                return Err(Refusal::Input(
                    "a reasoning row needs a thinkingLevelMap with `max`".to_owned(),
                ));
            }
            match credential_command {
                Some(argv) => {
                    row.insert(
                        "credentialCommand".to_owned(),
                        string_array(&split_argv(argv)?),
                    );
                }
                None => {
                    // Setup::credentialed_model falls back to the first resolved account row
                    // after all defaultModel choices; appending never changes a working default.
                    let label = provider_account(&setup, provider, provider_row.account_label())?;
                    row.insert(
                        "accounts".to_owned(),
                        toml::Value::Array(vec![toml::Value::String(label)]),
                    );
                }
            }
            let cost: toml::Table = priced(&[
                ("input", *input_price),
                ("output", *output_price),
                ("cacheRead", *cache_read_price),
                ("cacheWrite", *cache_write_price),
            ])?
            .into_iter()
            .collect();
            row.insert("cost".to_owned(), toml::Value::Table(cost));
            let edited = model_verbs::add(&old, &path, provider, id, &row).map_err(Refusal::Invalid)?;
            commit(&setup, &path, &old, edited, opts, None)
        }
        ModelsCmd::Edit {
            id,
            provider,
            set,
            dry_run,
            json,
        } => {
            if set.is_empty() {
                return Err(Refusal::Input(
                    "frank config models edit needs at least one --set KEY=VALUE".to_owned(),
                ));
            }
            let row = resolve(&rows, id, provider.as_deref())?;
            let fields = set
                .iter()
                .map(|pair| parse_set(pair))
                .collect::<Result<Vec<_>, _>>()?;
            check_fields(&fields, &row)?;
            let edited = model_verbs::set(
                &old,
                &path,
                &row.model.provider,
                &row.model.id,
                &fields,
            )
            .map_err(Refusal::Invalid)?;
            let opts = Opts {
                dry_run: *dry_run,
                json: *json,
            };
            commit(&setup, &path, &old, edited, opts, None)
        }
        ModelsCmd::Price {
            id,
            provider,
            input,
            output,
            cache_read,
            cache_write,
            dry_run,
            json,
        } => {
            let fields: Vec<(String, toml::Value)> = priced(&[
                ("input", *input),
                ("output", *output),
                ("cacheRead", *cache_read),
                ("cacheWrite", *cache_write),
            ])?
            .into_iter()
            .map(|(key, value)| (format!("cost.{key}"), value))
            .collect();
            if fields.is_empty() {
                return Err(Refusal::Input(
                    "frank config models price needs at least one of --input, --output, --cache-read, --cache-write"
                        .to_owned(),
                ));
            }
            let row = resolve(&rows, id, provider.as_deref())?;
            let edited = model_verbs::set(
                &old,
                &path,
                &row.model.provider,
                &row.model.id,
                &fields,
            )
            .map_err(Refusal::Invalid)?;
            let opts = Opts {
                dry_run: *dry_run,
                json: *json,
            };
            commit(&setup, &path, &old, edited, opts, None)
        }
        ModelsCmd::Rm {
            id,
            provider,
            dry_run,
            json,
        } => {
            let row = resolve(&rows, id, provider.as_deref())?;
            let (edited, removed) =
                model_verbs::remove(&old, &path, &row.model.provider, &row.model.id)
                    .map_err(Refusal::Input)?;
            let removal = Removal {
                snapshot: snapshot_path(&setup.agent_dir, &row.model.provider, &row.model.id, now_secs()),
                text: removed,
                provider: row.model.provider.clone(),
                id: row.model.id.clone(),
            };
            let opts = Opts {
                dry_run: *dry_run,
                json: *json,
            };
            commit(&setup, &path, &old, edited, opts, Some(removal))
        }
    }
}

fn show(id: &str, provider: Option<&str>, json: bool, trust_override: Option<bool>) -> Result<(), Refusal> {
    let setup = load(trust_override)?;
    let rows = catalog::load_merged(&setup.agent_dir).map_err(invalid)?;
    let row = resolve(&rows, id, provider)?;
    let text = frank_commands::model_verbs::show(&row, json).map_err(invalid)?;
    print!("{text}");
    Ok(())
}

/// The catalog row `id` names, with `provider` when given. Without it, `id` is a `provider/id`
/// selector or a bare id that names one row.
fn resolve(rows: &[ModelRow], id: &str, provider: Option<&str>) -> Result<ModelRow, Refusal> {
    match provider {
        Some(provider) => rows
            .iter()
            .find(|row| row.model.provider == provider && row.model.id == id)
            .cloned()
            .ok_or_else(|| Refusal::Input(format!("no model {provider}/{id}"))),
        None => catalog::find_in_rows(rows, id).map_err(|error| Refusal::Input(format!("{error:#}"))),
    }
}

/// Writes `edited` to `path` after the same checks `frank role use` makes: a live daemon refuses
/// the write and a dry run prints the diff. The candidate text is loaded and its `modelSets` checked
/// before anything is written. A removed row is kept at its snapshot path before `models.toml` changes.
fn commit(
    setup: &Setup,
    path: &Path,
    old: &str,
    mut edited: Edited,
    opts: Opts,
    removal: Option<Removal>,
) -> Result<(), Refusal> {
    let shipped = frank_commands::model_verbs::candidate(setup, &edited.text).map_err(invalid)?;
    if let Some(removal) = &removal {
        let still_applies = shipped
            .iter()
            .any(|row| row.model.provider == removal.provider && row.model.id == removal.id);
        if let Some(change) = edited.changes.first_mut() {
            change.new = if still_applies {
                "(shipped row applies)".to_owned()
            } else {
                "(removed)".to_owned()
            };
        }
    }
    if opts.dry_run {
        if opts.json {
            report(&edited.changes, path, None, &[], true);
        } else if edited.text == old {
            println!("nothing to change");
        } else {
            print!("{}", model_verbs::diff(path, old, &edited.text));
        }
        return Ok(());
    }
    frank_config::app::refuse_lane_live_write(
        frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
        &setup.app,
    )
    .map_err(|error| Refusal::Input(format!("{error:#}")))?;
    if edited.text == old {
        report(&[], path, None, &[], opts.json);
        return Ok(());
    }
    let mut warnings = Vec::new();
    if let Some(removal) = &removal {
        if let Some(dir) = removal.snapshot.parent() {
            std::fs::create_dir_all(dir).map_err(|error| Refusal::Invalid(error.to_string()))?;
        }
        model_verbs::write(&removal.snapshot, &removal.text).map_err(Refusal::Invalid)?;
        warnings.push(format!("removed row saved to {}", removal.snapshot.display()));
    }
    let backup = model_verbs::publish(path, old, &edited.text).map_err(Refusal::Invalid)?;
    report(&edited.changes, path, backup.as_deref(), &warnings, opts.json);
    Ok(())
}

/// The account a row of `provider` draws its key from when it names no `--credential-command`: the
/// provider's `default` label when `accounts.toml` holds it, else the first account of the provider.
/// Refused when the provider has no account, as `frank login` makes one.
fn provider_account(setup: &Setup, provider: &str, default: &str) -> Result<String, Refusal> {
    let auth_dir = frank_archive::accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    let loaded = frank_archive::accounts::load(&setup.agent_dir, auth_dir).map_err(invalid)?;
    let labels: Vec<&str> = loaded
        .file
        .accounts
        .iter()
        .filter(|account| account.provider == provider)
        .map(|account| account.label.as_str())
        .collect();
    if labels.contains(&default) {
        return Ok(default.to_owned());
    }
    labels.first().map(|label| (*label).to_owned()).ok_or_else(|| {
        Refusal::Input(format!(
            "a row needs --credential-command or an account for {provider}; run `frank login {provider} --key-env VAR` first"
        ))
    })
}

/// Where `rm` keeps a removed row: `_backups/models/<provider>-<id>-<secs>.toml` in the agent directory.
fn snapshot_path(agent_dir: &Path, provider: &str, id: &str, secs: u64) -> PathBuf {
    agent_dir
        .join("_backups")
        .join("models")
        .join(format!("{provider}-{}-{secs}.toml", id.replace('/', "_")))
}

fn report(changes: &[Change], path: &Path, backup: Option<&Path>, warnings: &[String], json: bool) {
    if json {
        let changed: Vec<_> = changes
            .iter()
            .map(|change| {
                json!({
                    "file": path.display().to_string(),
                    "key": change.key,
                    "old": change.old,
                    "new": change.new,
                })
            })
            .collect();
        let value = json!({
            "ok": true,
            "changed": changed,
            "backup": backup.map(|backup| backup.display().to_string()),
            "warnings": warnings,
        });
        println!("{value}");
        return;
    }
    if changes.is_empty() {
        println!("nothing to change");
    }
    for change in changes {
        println!("{}: {} -> {}", change.key, change.old, change.new);
    }
    if let Some(backup) = backup {
        println!("backup: {}", backup.display());
    }
    for warning in warnings {
        println!("warning: {warning}");
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}
