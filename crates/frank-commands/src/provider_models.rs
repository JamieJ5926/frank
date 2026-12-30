//! The one fetch path for a provider's model list: `GET {endpoint}/models` for `openai-completions`
//! and `GET {endpoint}/v1/models` for `anthropic-messages`, one `[[models]]` row per listed model
//! appended to `models.toml`. The openai mapping follows pi's OpenRouter catalog source
//! (`packages/ai/catalog/sources/openrouter.ts`: the tools filter, the reasoning flag, the context
//! and max-token fields) and jcode's pricing parse (`models_catalog_parse.rs`). The anthropic
//! entry mapping and its headers follow an earlier version of this fetch; the URL is built inline here.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use frank_ai::catalog;
use frank_types::MAX_USD;
use serde_json::Value;

use crate::provider_admin::{ListFailure, fetch_model_list};

/// The path an `openai-completions` provider lists its models on, under its base address.
pub(crate) const MODEL_LIST_PATH: &str = "/models";

/// Per-million-token prices. `None` is an unknown price, which the row leaves out.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Prices {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// One model from a fetched list, mapped to the fields a catalog row states. `None` is a field the
/// list does not state; nothing is invented for it.
#[derive(Debug, Clone, PartialEq)]
pub struct FetchedModel {
    pub id: String,
    pub context_window: Option<u32>,
    pub max_tokens: Option<u32>,
    pub reasoning: bool,
    /// The input modalities the list states (`text`, `image`). `None` when it states none.
    pub input: Option<Vec<&'static str>>,
    pub prices: Prices,
}

/// The shipped row fields a fetch and its rows depend on: the api and, for `anthropic-messages`,
/// the header values the shipped `[[models]]` row sets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ShippedRow {
    pub api: Option<String>,
    pub anthropic_version: Option<String>,
    pub api_key_header: Option<String>,
    pub api_key_prefix: Option<String>,
}

impl ShippedRow {
    /// The shipped row of `provider` (its first `[[models]]` row) with the api `frank provider add`
    /// reads from its `[[providers]]` row.
    pub fn load(provider: &str, api: Option<&str>) -> Result<Self> {
        let model = catalog::load()
            .context("reading the shipped model rows")?
            .into_iter()
            .map(|row| row.model)
            .find(|model| model.provider == provider);
        Ok(Self {
            api: api.map(str::to_owned),
            anthropic_version: model.as_ref().and_then(|m| m.anthropic_version.clone()),
            api_key_header: model.as_ref().and_then(|m| m.api_key_header.clone()),
            api_key_prefix: model.as_ref().and_then(|m| m.api_key_prefix.clone()),
        })
    }
}

/// Rows appended by one fetch, the listed models already in the merged catalog, and the listed
/// models that were not written because the list did not state a field the row needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    pub added: usize,
    pub present: usize,
    pub incomplete: usize,
}

fn supported_parameters(item: &Value) -> Option<&Vec<Value>> {
    item.get("supported_parameters").and_then(Value::as_array)
}

fn positive_u32(value: Option<&Value>) -> Option<u32> {
    value?
        .as_u64()
        .filter(|number| *number > 0)
        .and_then(|number| u32::try_from(number).ok())
}

/// A per-token price in the JSON as a string or a number, scaled to per million tokens. A missing,
/// negative or non-finite price is `None`, and so is an unbounded one: a per-million value at or
/// above `MAX_USD` is omitted, not clamped.
fn price(value: Option<&Value>) -> Option<f64> {
    let per_token = match value? {
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        Value::Number(number) => number.as_f64()?,
        _ => return None,
    };
    (per_token.is_finite() && per_token >= 0.0)
        .then(|| (per_token * 1e6 * 1e10).round() / 1e10)
        .filter(|per_million| *per_million < MAX_USD)
}

/// The input modalities an openai-completions item states, `text` and `image` only. Nothing stated,
/// or nothing of those two, is `None`.
fn openai_input(item: &Value) -> Option<Vec<&'static str>> {
    let modes: Vec<&'static str> = item
        .get("architecture")
        .and_then(|arch| arch.get("input_modalities"))
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|modality| match modality.as_str()? {
            "text" => Some("text"),
            "image" => Some("image"),
            _ => None,
        })
        .collect();
    (!modes.is_empty()).then_some(modes)
}

/// Maps the `data` items of a model list for `api`. An item without a non-empty string `id`, or whose
/// `supported_parameters` array lacks `tools`, is skipped. Ids are de-duplicated (first wins) and
/// the result is sorted by id. A field the item does not state is `None`.
pub fn parse_items(api: &str, items: &[Value]) -> Vec<FetchedModel> {
    let anthropic = api == "anthropic-messages";
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if supported_parameters(item)
            .is_some_and(|params| !params.iter().any(|param| param.as_str() == Some("tools")))
        {
            continue;
        }
        if !seen.insert(id) {
            continue;
        }
        let model = if anthropic {
            anthropic_entry(item, id)
        } else {
            openai_entry(item, id)
        };
        models.push(model);
    }
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models
}

fn openai_entry(item: &Value, id: &str) -> FetchedModel {
    let pricing = item.get("pricing");
    let reasoning = item.get("reasoning").and_then(Value::as_bool) == Some(true)
        || supported_parameters(item)
            .is_some_and(|params| params.iter().any(|p| p.as_str() == Some("reasoning")));
    FetchedModel {
        id: id.to_owned(),
        context_window: positive_u32(item.get("context_length")),
        max_tokens: positive_u32(
            item.get("top_provider")
                .and_then(|top| top.get("max_completion_tokens")),
        ),
        reasoning,
        input: openai_input(item),
        prices: Prices {
            input: price(pricing.and_then(|p| p.get("prompt"))),
            output: price(pricing.and_then(|p| p.get("completion"))),
            cache_read: price(pricing.and_then(|p| p.get("input_cache_read"))),
            cache_write: price(pricing.and_then(|p| p.get("input_cache_write"))),
        },
    }
}

/// An `anthropic-messages` model: `max_input_tokens` is the context window, `max_tokens` the output
/// limit, `capabilities.thinking.supported` the reasoning flag and `capabilities.image_input` the
/// image input. Text is always an input. The list carries no prices.
fn anthropic_entry(item: &Value, id: &str) -> FetchedModel {
    let thinking = item
        .get("capabilities")
        .and_then(|caps| caps.get("thinking"))
        .and_then(|thinking| thinking.get("supported"))
        .and_then(Value::as_bool);
    let image = item
        .get("capabilities")
        .and_then(|caps| caps.get("image_input"))
        .and_then(|image| image.get("supported"))
        .and_then(Value::as_bool);
    FetchedModel {
        id: id.to_owned(),
        context_window: positive_u32(item.get("max_input_tokens")),
        max_tokens: positive_u32(item.get("max_tokens")),
        reasoning: thinking == Some(true),
        input: image.map(|image| {
            if image {
                vec!["text", "image"]
            } else {
                vec!["text"]
            }
        }),
        prices: Prices::default(),
    }
}

/// Whether the list states every field the row of `model` needs. An openai-completions row needs
/// its input modalities; an anthropic-messages row also needs its output limit.
fn complete(model: &FetchedModel, anthropic: bool) -> bool {
    model.input.is_some() && (!anthropic || model.max_tokens.is_some())
}

/// The `[[models]]` row for one fetched model, which must be `complete`. Only the stated limits,
/// modalities and rates are written; the shipped row's header fields are copied when it sets them.
pub fn catalog_row(
    model: &FetchedModel,
    provider: &str,
    base_url: &str,
    label: &str,
    shipped: &ShippedRow,
) -> toml::Table {
    let mut row = toml::Table::new();
    row.insert("id".to_owned(), toml::Value::from(model.id.as_str()));
    row.insert("name".to_owned(), toml::Value::from(model.id.as_str()));
    row.insert(
        "api".to_owned(),
        toml::Value::from(shipped.api.as_deref().unwrap_or("openai-completions")),
    );
    row.insert("provider".to_owned(), toml::Value::from(provider));
    row.insert("baseUrl".to_owned(), toml::Value::from(base_url));
    if let Some(input) = &model.input {
        row.insert(
            "input".to_owned(),
            toml::Value::Array(input.iter().map(|mode| toml::Value::from(*mode)).collect()),
        );
    }
    if let Some(window) = model.context_window {
        row.insert(
            "contextWindow".to_owned(),
            toml::Value::from(i64::from(window)),
        );
    }
    if let Some(max) = model.max_tokens {
        row.insert("maxTokens".to_owned(), toml::Value::from(i64::from(max)));
    }
    if model.reasoning {
        row.insert("reasoning".to_owned(), toml::Value::from(true));
    }
    if let Some(header) = &shipped.api_key_header {
        row.insert(
            "apiKeyHeader".to_owned(),
            toml::Value::from(header.as_str()),
        );
    }
    if let Some(prefix) = &shipped.api_key_prefix {
        row.insert(
            "apiKeyPrefix".to_owned(),
            toml::Value::from(prefix.as_str()),
        );
    }
    if let Some(version) = &shipped.anthropic_version {
        row.insert(
            "anthropicVersion".to_owned(),
            toml::Value::from(version.as_str()),
        );
    }
    row.insert(
        "accounts".to_owned(),
        toml::Value::Array(vec![toml::Value::from(label)]),
    );
    row.insert("fetchedFrom".to_owned(), toml::Value::from(provider));
    let mut cost = toml::Table::new();
    for (key, rate) in [
        ("input", model.prices.input),
        ("output", model.prices.output),
        ("cacheRead", model.prices.cache_read),
        ("cacheWrite", model.prices.cache_write),
    ] {
        if let Some(rate) = rate {
            cost.insert(key.to_owned(), toml::Value::from(rate));
        }
    }
    row.insert("cost".to_owned(), toml::Value::Table(cost));
    row
}

/// Fetches the model list `base_url` serves to `key`. It writes nothing, and it reads no account row,
/// descriptor or stored key, so a sign-in runs it before it saves any of them. Only
/// `openai-completions` and `anthropic-messages` lists are fetched; `anthropic-messages` needs the
/// shipped row's `anthropicVersion`. The key is never part of an error.
pub fn fetch(
    shipped: &ShippedRow,
    base_url: &str,
    key: &str,
    timeout: Duration,
) -> Result<Vec<FetchedModel>, ListFailure> {
    let anthropic = match shipped.api.as_deref() {
        None | Some("openai-completions") => false,
        Some("anthropic-messages") => true,
        Some(api) => return Err(format!("no model list for api {api}").into()),
    };
    let items = if anthropic {
        let Some(version) = shipped.anthropic_version.as_deref() else {
            return Err("the shipped row has no anthropicVersion".to_owned().into());
        };
        fetch_model_list(
            base_url,
            "/v1/models",
            &[("x-api-key", key), ("anthropic-version", version)],
            timeout,
        )
    } else {
        let bearer = format!("Bearer {key}");
        fetch_model_list(
            base_url,
            MODEL_LIST_PATH,
            &[("Authorization", bearer.as_str())],
            timeout,
        )
    }
    .map_err(|failure| match failure {
        ListFailure::Other(reason) => ListFailure::Other(reason.replace(key, "<redacted>")),
        refused @ ListFailure::KeyRefused(_) => refused,
    })?;
    let api = shipped.api.as_deref().unwrap_or("openai-completions");
    Ok(parse_items(api, &items))
}

/// Appends each complete model of `models` not already in the merged catalog to `agent_dir`'s
/// `models.toml`, as rows of `provider` that draw on the account `label`. An `Err` is the reason the
/// list was not written.
pub fn write(
    agent_dir: &Path,
    provider: &str,
    shipped: &ShippedRow,
    base_url: &str,
    label: &str,
    models: &[FetchedModel],
) -> Result<Written, String> {
    let anthropic = shipped.api.as_deref() == Some("anthropic-messages");
    let merged = frank_ai::catalog::load_merged(agent_dir).map_err(|error| format!("{error:#}"))?;
    let known: HashSet<(&str, &str)> = merged
        .iter()
        .map(|row| (row.model.provider.as_str(), row.model.id.as_str()))
        .collect();
    let mut rows = Vec::new();
    let mut present = 0;
    let mut incomplete = 0;
    for model in models {
        if known.contains(&(provider, model.id.as_str())) {
            present += 1;
        } else if !complete(model, anthropic) {
            incomplete += 1;
        } else {
            rows.push(catalog_row(model, provider, base_url, label, shipped));
        }
    }
    let added = rows.len();
    if !rows.is_empty() {
        let path = agent_dir.join(frank_ai::catalog::USER_MODELS_FILE);
        frank_config::model_row::append_catalog_rows(&path, &rows)?;
    }
    Ok(Written {
        added,
        present,
        incomplete,
    })
}

/// The one line printed when a model list was not written.
pub fn notice(provider: &str, reason: &str) -> String {
    format!(
        "provider {provider}: no model list fetched ({reason}); add a model row with `frank config models add <model-id> --provider {provider}`, or run `frank provider models {provider}` once the provider serves a list"
    )
}
