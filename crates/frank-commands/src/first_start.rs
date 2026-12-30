//! The first screen `frank` shows when nobody is signed in: one line per provider the catalog titles,
//! a model on this computer, and the way each line is taken. A try asks the chosen model one short
//! question and, when it answers, saves the model as `defaultModel`. The browser and code sign-ins are
//! `login::text` and a typed key is saved by `accounts::add`, the same owners the commands use.

use anyhow::{Context, Result, bail};
use frank_ai::accounts::credential_failure;
use frank_ai::catalog::{self, AuthKind, ProviderRow};
use frank_ai::retry::ProviderError;
use frank_archive::accounts::{auth_dir, load as load_accounts};
use frank_ai::oauth::login::Pasted;
use frank_archive::probe;
use frank_runtime::generation::Catalog;
use frank_runtime::runtime;
use frank_runtime::runtime::setup::Setup;
use frank_settings::providers::AccountsSettings;
use frank_settings::write_value;
use frank_types::{FailureCode, ThinkingLevel};
use serde_json::Value;
use std::time::Duration;

use crate::accounts::{self, OnExisting};
use crate::login;
use crate::provider_admin::fetch_model_list;
use crate::provider_models::{self, FetchedModel};

/// The question a first try asks the model.
const GREETING: &str = "Say hello in one short, friendly sentence.";
/// The title of the one line that stands for the models on this computer.
const LOCAL_TITLE: &str = "A model on this computer";
/// The id of the one line that stands for the models on this computer.
const LOCAL_ID: &str = "local";
/// The API a model on this computer answers in, which its model list is read as.
const LOCAL_API: &str = "openai-completions";
/// The milliseconds the screen waits for a model list on this computer: a server here lists its
/// models at once.
const LOCAL_WAIT_MS: u64 = 2000;
/// The most characters of a provider's own error text a message shows.
const ERROR_TEXT_CHARS: usize = 160;
/// The words after a provider's title on its key line, when the provider also signs in with a login.
const KEY_LINE_SUFFIX: &str = "with a key";
/// What a person sees when no model on this computer answers.
const NOTHING_ANSWERED: &str = "Nothing answered on this computer. Start Ollama, LM Studio or llama.cpp, then press Enter. You can get Ollama at https://ollama.com";
/// What a person sees on Enter at an empty key line.
pub const NO_KEY: &str = "Paste a key, then press Enter, or press Esc to go back.";

/// How a person signs in to one line of the first screen when nothing on the machine can be taken.
#[derive(Debug, Clone)]
pub enum Way {
    /// A sign-in in the browser.
    Browser,
    /// A sign-in with a code shown on screen.
    Code,
    /// A typed key, with the web page where a person gets one.
    Key { page: Option<String> },
    /// A model that runs on this computer.
    Local,
}

/// One line of the first screen.
#[derive(Debug, Clone)]
pub struct Choice {
    pub id: String,
    pub title: String,
    pub way: Way,
    /// What was found on this machine: the variable's name, or the local server that answered.
    pub found: Option<String>,
    /// A local server that answered but lists no chat model, by its catalog title.
    pub no_model: Option<String>,
    /// The provider's catalog default model; `None` on the local line or a row without one.
    pub model: Option<String>,
}

impl Choice {
    /// The words beside the title.
    pub fn note(&self) -> String {
        let status = match (&self.way, &self.found) {
            (Way::Local, _) if self.no_model.is_some() => format!(
                "{} is running, but lists no chat model; load one first",
                self.no_model.as_deref().unwrap_or_default()
            ),
            (Way::Local, Some(title)) => format!("{title} is running, Enter to use it"),
            (_, Some(name)) => format!("key found ({name}), Enter to use it"),
            (Way::Browser, None) => "sign in with your browser".to_owned(),
            (Way::Code, None) => "sign in with a code".to_owned(),
            (Way::Key { .. }, None) => "paste a key".to_owned(),
            (Way::Local, None) => "start Ollama, LM Studio or llama.cpp first".to_owned(),
        };
        match &self.model {
            Some(model) => format!("{status} · {model}"),
            None => status,
        }
    }
}

/// The model that answered and what it said.
#[derive(Debug, Clone)]
pub struct Reply {
    pub selector: String,
    pub title: String,
    pub text: String,
}

/// Why a try failed, in plain words. `refused`: the key or sign-in itself was turned down.
#[derive(Debug, Clone)]
pub struct Trouble {
    pub message: String,
    pub refused: bool,
}

/// Whether the first screen is shown: no safe run, no account, and no chosen model that still has its
/// key or sign-in. A default row whose own-login credential resolves (without a provider env
/// fallback) counts as signed in, and so does
/// a relay row or a row with a custom credential command, even when no `defaultModel` is set.
pub async fn needed(setup: &Setup) -> Result<bool> {
    if frank_settings::safe::active() {
        return Ok(false);
    }
    let file = load_accounts(
        &setup.agent_dir,
        auth_dir(setup.global_only.settings.auth_dir.as_deref()),
    )?;
    if !file.file.accounts.is_empty() {
        return Ok(false);
    }
    let default = Catalog::load(&setup.agent_dir)
        .and_then(|catalog| runtime::default_model_opt(&setup.loaded, &setup.app, &catalog))
        .ok()
        .flatten();
    if let Some(row) = &default {
        if row.relay.is_some() || (!row.credential_command.is_empty() && !row.reads_own_login()) {
            return Ok(false);
        }
        if row.reads_own_login()
            && frank_ai::credentials::api_key_for(
                row,
                Some(&frank_ai::accounts::keychain_account(row)),
            )
            .await
            .is_ok()
        {
            return Ok(false);
        }
    }
    if matches!(
        setup.loaded.settings.default_model.as_deref(),
        None | Some("")
    ) {
        return Ok(true);
    }
    let Some(row) = default else {
        return Ok(false);
    };
    let providers = catalog::providers(&setup.agent_dir)?;
    let Some(provider) = providers
        .iter()
        .find(|provider| provider.id == row.model.provider)
    else {
        return Ok(false);
    };
    if provider.auth == AuthKind::None {
        return Ok(false);
    }
    Ok(!frank_ai::credentials::has_own_key(&row.model.provider))
}

/// The lines of the first screen: the providers the catalog titles, in catalog order, with the models
/// on this computer folded into one line. Lines whose key is found come first.
pub async fn choices(setup: &Setup) -> Result<Vec<Choice>> {
    let providers = catalog::providers(&setup.agent_dir)?;
    let candidates = local_candidates(&providers);
    let (local_found, local_no_model) = match first_answering(&candidates).await? {
        None => (None, None),
        Some((index, items)) => {
            let candidate = &candidates[index];
            let listed = provider_models::parse_items(LOCAL_API, &items);
            if pick_model(&listed, candidate.row.default_model.as_deref()).is_some() {
                (Some(candidate.title.clone()), None)
            } else {
                (None, Some(candidate.title.clone()))
            }
        }
    };
    let mut choices = Vec::new();
    let mut local_listed = false;
    for (row, title) in providers
        .iter()
        .filter_map(|row| row.title.as_deref().map(|title| (row, title)))
    {
        let found = row
            .credential_env
            .as_deref()
            .filter(|name| env_has_value(name))
            .map(str::to_owned);
        let key = Way::Key {
            page: row.key_page.clone(),
        };
        // A login with a key page also takes a key, on its own line; the found key marks that line.
        let lines = match row.auth {
            AuthKind::OAuth if row.key_page.is_some() => vec![
                (Way::Browser, title.to_owned(), None),
                (key, format!("{title} {KEY_LINE_SUFFIX}"), found),
            ],
            AuthKind::OAuth => vec![(Way::Browser, title.to_owned(), found)],
            AuthKind::Device => vec![(Way::Code, title.to_owned(), found)],
            AuthKind::ApiKey => vec![(key, title.to_owned(), found)],
            AuthKind::None => {
                if !local_listed {
                    local_listed = true;
                    choices.push(Choice {
                        id: LOCAL_ID.to_owned(),
                        title: LOCAL_TITLE.to_owned(),
                        way: Way::Local,
                        found: local_found.clone(),
                        no_model: local_no_model.clone(),
                        model: None,
                    });
                }
                continue;
            }
        };
        for (way, title, found) in lines {
            choices.push(Choice {
                id: row.id.clone(),
                title,
                way,
                found,
                no_model: None,
                model: row.default_model.clone(),
            });
        }
    }
    choices.sort_by_key(|choice| choice.found.is_none());
    Ok(choices)
}

/// Takes what was found, or the local model. A found key is proven with one reply from the provider's
/// default model; a local model is listed again first, and the first one that answers is used.
pub async fn take(setup: &Setup, choice: &Choice) -> Result<Reply, Trouble> {
    let (title, selector) = match &choice.way {
        Way::Local => match local_model(setup).await {
            Ok(LocalPick::Found { title, selector }) => (title, selector),
            Ok(LocalPick::Nobody) => {
                return Err(Trouble {
                    message: NOTHING_ANSWERED.to_owned(),
                    refused: false,
                });
            }
            Ok(LocalPick::NoModel { title }) => {
                return Err(Trouble {
                    message: format!(
                        "{title} is running, but lists no chat model. Load or pull a model in {title}, then press Enter to try again."
                    ),
                    refused: false,
                });
            }
            Err(error) => return Err(failed(&error, &choice.way, &choice.title, None)),
        },
        _ => match selector_for(setup, &choice.id) {
            Ok(selector) => (choice.title.clone(), selector),
            Err(error) => return Err(failed(&error, &choice.way, &choice.title, None)),
        },
    };
    let text = greet(setup, &selector, &choice.way, &title, None).await?;
    answer(setup, &title, selector, text)
}

/// Proves a typed key with one reply, then saves it. A key that is refused is never saved, and nor is
/// a key whose reply is empty.
pub async fn with_key(setup: &Setup, choice: &Choice, key: &str) -> Result<Reply, Trouble> {
    let key = key.trim();
    if key.is_empty() {
        return Err(Trouble {
            message: NO_KEY.to_owned(),
            refused: false,
        });
    }
    let row = provider_row(setup, &choice.id)
        .map_err(|error| failed(&error, &choice.way, &choice.title, Some(key)))?;
    let selector =
        selector_of(&row).map_err(|error| failed(&error, &choice.way, &choice.title, Some(key)))?;
    let earlier = frank_ai::credentials::remove_runtime_key(&choice.id);
    frank_ai::credentials::set_runtime_key(&choice.id, key);
    let text = match greet(setup, &selector, &choice.way, &choice.title, Some(key)).await {
        Ok(text) => text,
        Err(trouble) => {
            frank_ai::credentials::remove_runtime_key(&choice.id);
            if let Some(earlier) = earlier {
                frank_ai::credentials::set_runtime_key(&choice.id, &earlier);
            }
            return Err(trouble);
        }
    };
    save_key(choice, key, row.credential_env.as_deref()).await?;
    answer(setup, &choice.title, selector, text)
}

/// Runs the browser or code sign-in, then asks the reply. `on_notice` gets each line to show, such as
/// the page address. `paste` receives the lines a person types while the sign-in waits.
pub async fn sign_in(
    setup: &Setup,
    choice: &Choice,
    on_notice: &mut (dyn FnMut(&str) + Send),
    paste: &mut Pasted,
) -> Result<Reply, Trouble> {
    let (warnings, outcome) = login::text(&choice.id, None, true, None, on_notice, paste).await;
    for warning in &warnings {
        on_notice(warning.as_str());
    }
    if let Err(error) = outcome {
        return Err(failed(&error, &choice.way, &choice.title, None));
    }
    let selector = selector_for(setup, &choice.id)
        .map_err(|error| failed(&error, &choice.way, &choice.title, None))?;
    let text = greet(setup, &selector, &choice.way, &choice.title, None).await?;
    answer(setup, &choice.title, selector, text)
}

/// The catalog row of `id`.
fn provider_row(setup: &Setup, id: &str) -> Result<ProviderRow> {
    catalog::providers(&setup.agent_dir)?
        .into_iter()
        .find(|row| row.id == id)
        .with_context(|| format!("the catalog has no row for {id}"))
}

/// The model a try of `row` asks: its default model, named as `provider/id`.
fn selector_of(row: &ProviderRow) -> Result<String> {
    let model = row
        .default_model
        .as_deref()
        .with_context(|| format!("the catalog names no default model for {}", row.id))?;
    Ok(format!("{}/{model}", row.id))
}

fn selector_for(setup: &Setup, id: &str) -> Result<String> {
    selector_of(&provider_row(setup, id)?)
}

/// Whether the environment variable `name` holds a key. Its value is only tested, never shown.
fn env_has_value(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

/// A local catalog row a try can ask: its row, its title and the base address its list is read from.
struct LocalRow {
    row: ProviderRow,
    title: String,
    endpoint: String,
}

fn local_candidates(providers: &[ProviderRow]) -> Vec<LocalRow> {
    providers
        .iter()
        .filter(|row| row.auth == AuthKind::None)
        .filter_map(|row| {
            Some(LocalRow {
                title: row.title.clone()?,
                endpoint: row.base_url.clone()?,
                row: row.clone(),
            })
        })
        .collect()
}

/// Asks each local model list at the same time, and answers the index and list of the first row, in
/// catalog order, that answers.
async fn first_answering(rows: &[LocalRow]) -> Result<Option<(usize, Vec<Value>)>> {
    let asks: Vec<_> = rows
        .iter()
        .map(|row| {
            let endpoint = row.endpoint.clone();
            tokio::task::spawn_blocking(move || {
                fetch_model_list(
                    &endpoint,
                    provider_models::MODEL_LIST_PATH,
                    &[],
                    Duration::from_millis(LOCAL_WAIT_MS),
                )
            })
        })
        .collect();
    let mut first = None;
    for (index, ask) in asks.into_iter().enumerate() {
        let answer = ask.await.context("asking the models on this computer")?;
        if let Ok(items) = answer
            && first.is_none()
        {
            first = Some((index, items));
        }
    }
    Ok(first)
}

/// The model a first try on this computer asks.
enum LocalPick {
    /// The server's title and the `provider/id` selector to ask.
    Found { title: String, selector: String },
    /// No local server answered.
    Nobody,
    /// The named server answered but lists no chat model.
    NoModel { title: String },
}

/// The model a try on this computer asks, with its title, listed again now. The provider's default
/// model is taken when its list has it, else the first listed model that is not an embedding model; a
/// model with no catalog row yet gets one in `models.toml`.
async fn local_model(setup: &Setup) -> Result<LocalPick> {
    let providers = catalog::providers(&setup.agent_dir)?;
    let candidates = local_candidates(&providers);
    let Some((index, items)) = first_answering(&candidates).await? else {
        return Ok(LocalPick::Nobody);
    };
    let candidate = &candidates[index];
    let listed = provider_models::parse_items(LOCAL_API, &items);
    let Some(model) = pick_model(&listed, candidate.row.default_model.as_deref()) else {
        return Ok(LocalPick::NoModel {
            title: candidate.title.clone(),
        });
    };
    let known = frank_ai::catalog::load_merged(&setup.agent_dir)?
        .iter()
        .any(|row| row.model.provider == candidate.row.id && row.model.id == model.id);
    if !known {
        append_row(setup, candidate, model)?;
    }
    Ok(LocalPick::Found {
        title: candidate.title.clone(),
        selector: format!("{}/{}", candidate.row.id, model.id),
    })
}

/// The model a try asks on this computer: the default when the list has it, else the first listed
/// model that is not an embedding model.
fn pick_model<'a>(listed: &'a [FetchedModel], default: Option<&str>) -> Option<&'a FetchedModel> {
    default
        .and_then(|id| listed.iter().find(|model| model.id == id))
        .or_else(|| {
            listed
                .iter()
                .find(|model| !model.id.to_ascii_lowercase().contains("embed"))
        })
}

/// Appends the shipped model row of `candidate`'s provider to `models.toml`, with `model`'s id and,
/// when the list states one, its context window.
fn append_row(setup: &Setup, candidate: &LocalRow, model: &FetchedModel) -> Result<()> {
    let shipped: toml::Table =
        toml::from_str(catalog::MODELS_TOML).context("reading the shipped model rows")?;
    let mut row = shipped
        .get("models")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
        .find(|table| {
            table.get("provider").and_then(toml::Value::as_str) == Some(candidate.row.id.as_str())
        })
        .cloned()
        .with_context(|| format!("the shipped model rows have no row for {}", candidate.row.id))?;
    row.insert("id".to_owned(), toml::Value::from(model.id.as_str()));
    row.insert("name".to_owned(), toml::Value::from(model.id.as_str()));
    if let Some(window) = model.context_window {
        row.insert(
            "contextWindow".to_owned(),
            toml::Value::from(i64::from(window)),
        );
    }
    frank_config::model_row::append_catalog_rows(
        &setup.agent_dir.join(catalog::USER_MODELS_FILE),
        &[row],
    )
    .map_err(anyhow::Error::msg)
}

/// Asks `selector` the greeting and answers its trimmed text. An empty reply and any failure become a
/// `Trouble`; the key in `secret`, if any, is taken out of the failure text.
async fn greet(
    setup: &Setup,
    selector: &str,
    way: &Way,
    title: &str,
    secret: Option<&str>,
) -> Result<String, Trouble> {
    let settings = &setup.loaded.settings;
    let policy = settings.get::<AccountsSettings>().cooldown_policy();
    let text = probe::ask(
        selector,
        GREETING,
        &setup.agent_dir,
        auth_dir(setup.global_only.settings.auth_dir.as_deref()),
        policy,
        &[],
        ThinkingLevel::Off,
        settings.http_idle_timeout_ms,
        settings.http_stream_event_max_bytes,
    )
    .await
    .map_err(|error| failed(&error, way, title, secret))?;
    let text = text.trim().to_owned();
    if text.is_empty() {
        return Err(Trouble {
            message: format!("{title} sent back an empty reply. Press Enter to try again."),
            refused: false,
        });
    }
    Ok(text)
}

/// Saves `selector` as the chosen model and answers the reply.
fn answer(setup: &Setup, title: &str, selector: String, text: String) -> Result<Reply, Trouble> {
    write_value(&setup.global_file, "defaultModel", &selector).map_err(|error| Trouble {
        message: format!("Could not save the choice: {error:#}"),
        refused: false,
    })?;
    Ok(Reply {
        selector,
        title: title.to_owned(),
        text,
    })
}

/// Stores a proven key through the one add owner, with the base address the catalog names. The save
/// runs off the async thread, since it blocks. The save asks the provider for its model list first: a key
/// refused there is reported as any refused key. On any other failure the message names the variable the
/// key goes in, when the row has one.
async fn save_key(
    choice: &Choice,
    key: &str,
    variable: Option<&str>,
) -> Result<(), Trouble> {
    let owned = key.to_owned();
    let provider = choice.id.clone();
    let saved = tokio::task::spawn_blocking(move || -> Result<()> {
        let loaded = Setup::load(None)?;
        let base_url = match login::choose(&loaded.agent_dir, &provider)? {
            login::Choice::Key { base_url, .. }
            | login::Choice::Flow {
                base_url,
                takes_key: true,
                ..
            } => base_url,
            _ => bail!("{provider} does not take a key"),
        };
        accounts::add(
            &loaded,
            &provider,
            base_url.as_deref(),
            &owned,
            OnExisting::Replace,
            true,
        )?;
        Ok(())
    })
    .await;
    let reason = match saved {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(error))
            if error
                .downcast_ref::<ProviderError>()
                .is_some_and(credential_failure) =>
        {
            return Err(failed(&error, &choice.way, &choice.title, Some(key)));
        }
        Ok(Err(error)) => format!("{error:#}"),
        Err(error) => error.to_string(),
    };
    Err(Trouble {
        message: save_message(&redact(&reason, Some(key)), variable),
        refused: false,
    })
}

/// The message for a key this computer would not keep, naming the variable the key goes in when the
/// row has one.
fn save_message(reason: &str, variable: Option<&str>) -> String {
    match variable {
        Some(variable) => format!(
            "The key works, but this computer has nowhere safe to keep it ({reason}). Set {variable} to the key in your shell and start frank again."
        ),
        None => format!(
            "The key works, but this computer has nowhere safe to keep it ({reason})."
        ),
    }
}

/// The plain words for a failed try. The provider's own error is read by its code, not its text. The
/// text is shown only when no code names the failure, and never with the key in it.
fn failed(error: &anyhow::Error, way: &Way, title: &str, secret: Option<&str>) -> Trouble {
    let provider = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ProviderError>());
    if provider.is_some_and(credential_failure) {
        let message = match way {
            Way::Browser | Way::Code => {
                format!("{title} did not accept that sign-in. Press Enter to sign in again.")
            }
            Way::Key { .. } | Way::Local => format!(
                "{title} did not accept that key. Check that you copied all of it, then try again."
            ),
        };
        return Trouble {
            message,
            refused: true,
        };
    }
    let local = matches!(way, Way::Local);
    let message = match provider.map(|failure| failure.code) {
        Some(FailureCode::Quota) => format!(
            "Your {title} account has no credit left. Add some on its website, or pick another line."
        ),
        Some(FailureCode::RateLimited | FailureCode::Server) => {
            format!("{title} is busy. Wait a minute, then press Enter to try again.")
        }
        Some(FailureCode::Transport | FailureCode::Timeout | FailureCode::FirstTokenTimeout)
            if local =>
        {
            NOTHING_ANSWERED.to_owned()
        }
        Some(FailureCode::Transport | FailureCode::Timeout | FailureCode::FirstTokenTimeout) => {
            format!(
                "Could not reach {title}. Check your internet connection, then press Enter to try again."
            )
        }
        _ => format!(
            "{title} could not reply. It said: {}. Press Enter to try again, or pick another line.",
            first_line(&redact(&format!("{error:#}"), secret))
        ),
    };
    Trouble {
        message,
        refused: false,
    }
}

/// The first line of `text`, at most `ERROR_TEXT_CHARS` characters.
fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(ERROR_TEXT_CHARS)
        .collect()
}

/// `text` with the key taken out, so a key is never shown.
fn redact(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(secret) => text.replace(secret, "<redacted>"),
        None => text.to_owned(),
    }
}
