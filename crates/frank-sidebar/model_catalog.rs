//! The model catalog and the merged settings behind it. The shipped `config/models.toml` asset is the
//! base; the frank-owned `$HOME/.frank/models.toml`, when it exists, is overlaid on it key by key
//! (`deep_merge`: objects merge per key, arrays and scalars replace). `ModelsFile` is the typed shape of
//! both. `daemon_model` reads the merged `[defaults] daemon`; `context_window_for` reads the declared
//! context windows the Models tab prints.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};

use serde::Deserialize;
use serde_json::Value;

use crate::panel_assets::asset_path;

/// Env override for the catalog path, so tests never touch the live file.
const CATALOG_ENV: &str = "FRANK_MODELS_YML";
/// The shipped catalog asset, resolved through `asset_path`.
const SHIPPED_MODELS: &str = "config/models.toml";
/// Gates the parse-error `eprintln!` below to at most one line per process, however many times the
/// catalog is re-read.
static WARNED: Once = Once::new();

/// `[defaults]` in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DefaultsSection {
    /// Machine-wide chat model.
    #[serde(default)]
    pub global: Option<String>,
    /// Daemon transport model, the fallback for every seat and role.
    #[serde(default)]
    pub daemon: Option<String>,
}

/// `[models."id"]` in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ModelEntry {
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub key_env: Option<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    /// Declared output-token limit for this model id.
    #[serde(default)]
    pub max_tokens: Option<u64>,
    /// Declared reasoning-disable mode string for this model id. The value callers test for is
    /// `none-effort`.
    #[serde(default)]
    pub reasoning_disable_mode: Option<String>,
}

/// `[roles.X]` in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct RoleEntry {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub fallbacks: Vec<String>,
}

/// `[seats.X]` in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SeatEntry {
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// `None` (key omitted) inherits the role chain. `Some(vec![])` disables fallbacks.
    #[serde(default)]
    pub fallbacks: Option<Vec<String>>,
}

/// Parsed `~/.frank/models.toml`, and the shipped asset it is laid over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ModelsFile {
    #[serde(default)]
    pub defaults: DefaultsSection,
    #[serde(default)]
    pub models: HashMap<String, ModelEntry>,
    #[serde(default)]
    pub roles: HashMap<String, RoleEntry>,
    #[serde(default)]
    pub seats: HashMap<String, SeatEntry>,
    #[serde(rename = "modelRoles", default)]
    pub model_roles: BTreeMap<String, String>,
    #[serde(rename = "agentModelOverrides", default)]
    pub agent_model_overrides: BTreeMap<String, String>,
    #[serde(default)]
    pub retry: RetryEntry,
    #[serde(default)]
    pub providers: HashMap<String, ProviderEntry>,
    #[serde(default)]
    pub web_search: WebSearchEntry,
    #[serde(default)]
    pub tiers: TierSection,
}

/// `[retry]` in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct RetryEntry {
    #[serde(rename = "fallbackChains", default)]
    pub fallback_chains: BTreeMap<String, Vec<String>>,
}

/// `[providers.<name>]` in `models.toml`: one provider's endpoint and key names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct ProviderEntry {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub key_env: Option<String>,
    /// Env var the provider adapter reads its key from. Distinct from `key_env`, the chat key.
    #[serde(default)]
    pub adapter_key_env: Option<String>,
    #[serde(default)]
    pub keychain_service: Option<String>,
    /// Every other key under `[providers.<name>]`.
    #[serde(flatten)]
    pub extra: BTreeMap<String, String>,
}

/// `[web_search]` in `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct WebSearchEntry {
    #[serde(default)]
    pub gemini_model: Option<String>,
}

/// `[tiers]` in `models.toml`: exact model ids per tier. Family heuristics stay in code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TierSection {
    #[serde(default)]
    pub worker: Vec<String>,
    #[serde(default)]
    pub judgment: Vec<String>,
}

impl ModelsFile {
    /// Declared context window for one model id, if any.
    pub fn context_window(&self, model: &str) -> Option<u64> {
        self.models.get(model).and_then(|e| e.context_window)
    }
}

/// Blank (empty or whitespace-only) values count as absent, so a stray `model = ""` never wins empty.
fn present(value: Option<&str>) -> Option<String> {
    let raw = value?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Single owner of `$HOME/.frank/models.toml`. `None` when HOME is unset or empty.
pub fn models_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(Path::new(&home).join(".frank").join("models.toml"))
}

/// `[defaults] daemon`: model a fresh daemon uses for seats with no model.
pub fn daemon_model() -> Result<String, String> {
    let (path, models) = required_models()?;
    required(&path, "defaults.daemon", models.defaults.daemon.as_deref())
}

/// The shipped asset's path, the native file's path when it exists, and the merged settings value.
type Settings = (PathBuf, Option<PathBuf>, Value);

/// Last successfully merged settings layers, kept so a bad edit mid-session does not fail turns that
/// already had a good configuration. Every reader goes through `settings_source`, so this one copy backs
/// them all.
static LAST_GOOD_SETTINGS: Mutex<Option<Settings>> = Mutex::new(None);

/// The merged settings in effect. The shipped `config/models.toml` asset is mandatory; a native
/// `~/.frank/models.toml`, when it exists, is overlaid on it key by key with `deep_merge`. Each layer is
/// read and parsed on its own, so a read or parse failure names the layer that broke. A missing shipped
/// asset is an error naming every path tried. A malformed layer is authoritative unless a last good merge
/// exists.
fn settings_source() -> Result<Settings, String> {
    let parsed = read_settings_source();
    let mut last_good = LAST_GOOD_SETTINGS
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    match parsed {
        Ok(source) => {
            *last_good = Some(source.clone());
            Ok(source)
        }
        Err(error) => match last_good.as_ref() {
            Some((asset, native, value)) => {
                eprintln!("frank: ignoring unreadable models file; keeping last good settings: {error}");
                Ok((asset.clone(), native.clone(), value.clone()))
            }
            None => Err(error),
        },
    }
}

fn read_settings_source() -> Result<Settings, String> {
    let asset = asset_path(SHIPPED_MODELS).map_err(|error| error.to_string())?;
    let mut merged = read_layer(&asset)?;
    let native = models_path().filter(|path| path.is_file());
    if let Some(native) = &native {
        deep_merge(&mut merged, read_layer(native)?);
    }
    Ok((asset, native, merged))
}

/// One settings layer as a raw TOML-to-JSON value. Read and parse errors name this layer's path.
fn read_layer(path: &Path) -> Result<Value, String> {
    let text = fs::read_to_string(path).map_err(|error| {
        format!("cannot read config file \"{}\": {error}", path.display())
    })?;
    toml::from_str(&text).map_err(|error| {
        format!(
            "cannot parse config: cannot parse models file \"{}\": {error}",
            path.display()
        )
    })
}

/// Deserialize the merged settings value into the typed shape. A failure names every layer that
/// participated in the merge.
fn from_settings(asset: &Path, native: Option<&Path>, value: Value) -> Result<ModelsFile, String> {
    serde_json::from_value(value).map_err(|error| {
        let layers = match native {
            Some(native) => format!("\"{}\" overlaid by \"{}\"", asset.display(), native.display()),
            None => format!("\"{}\"", asset.display()),
        };
        format!("cannot parse config: cannot parse models file {layers}: {error}")
    })
}

/// Parsed merged settings and the asset path they are anchored to.
fn required_models() -> Result<(PathBuf, ModelsFile), String> {
    let (asset, native, value) = settings_source()?;
    let models = from_settings(&asset, native.as_deref(), value)?;
    Ok((native.unwrap_or(asset), models))
}

/// One required setting, named by its dotted key. A blank value counts as missing.
fn required(path: &Path, key: &str, value: Option<&str>) -> Result<String, String> {
    present(value).ok_or_else(|| {
        format!(
            "cannot read config file \"{}\": missing required key `{key}`",
            path.display()
        )
    })
}

/// Overlays `over` onto `base`, the overlay winning. Objects recurse per key; arrays and scalars replace
/// wholesale, including an explicit `[]`.
fn deep_merge(base: &mut Value, over: Value) {
    match (base, over) {
        (Value::Object(base_map), Value::Object(over_map)) => {
            for (key, over_val) in over_map {
                match base_map.get_mut(&key) {
                    Some(base_val) => deep_merge(base_val, over_val),
                    None => {
                        base_map.insert(key, over_val);
                    }
                }
            }
        }
        (base_slot, over_val) => {
            *base_slot = over_val;
        }
    }
}

/// The catalog the declared windows come from: `FRANK_MODELS_YML` when it is set (the only file), else the
/// shipped asset with a present `$HOME/.frank/models.toml` laid over it, so a fresh install still knows the
/// declared windows. When the shipped asset cannot be resolved or read, the user file alone is used. A file
/// that exists but cannot be read or parsed is named on stderr at most once per process and treated as
/// empty: a typo in the catalog must not be silent, but it must never fail a run.
fn load_catalog() -> ModelsFile {
    if let Some(path) = std::env::var_os(CATALOG_ENV) {
        return read_catalog(&PathBuf::from(path));
    }
    let mut catalog = asset_path(SHIPPED_MODELS)
        .map(|path| read_catalog(&path))
        .unwrap_or_default();
    if let Some(user) = models_path().filter(|path| path.is_file()) {
        overlay(&mut catalog, read_catalog(&user));
    }
    catalog
}

/// One catalog layer, with a missing file and a broken file both empty.
fn read_catalog(path: &Path) -> ModelsFile {
    match read_models_from(path) {
        Ok(Some(models)) => models,
        Ok(None) => ModelsFile::default(),
        Err(error) => {
            WARNED.call_once(|| {
                eprintln!("frank: {error}; ignoring that model catalog layer");
            });
            ModelsFile::default()
        }
    }
}

/// One models file read as TOML: `Ok(None)` when the file is absent, and a read or parse error names it.
fn read_models_from(path: &Path) -> Result<Option<ModelsFile>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("cannot read models file \"{}\": {error}", path.display()));
        }
    };
    toml::from_str(&text)
        .map(Some)
        .map_err(|error| format!("cannot parse models file \"{}\": {error}", path.display()))
}

/// Lays `user` over `shipped`: a model id the user declares replaces the shipped row, and shipped-only ids
/// stay. Only the `[models]` table is read from a catalog, so only it is laid over.
fn overlay(shipped: &mut ModelsFile, user: ModelsFile) {
    shipped.models.extend(user.models);
}

/// The entry keyed by `model` itself, when the catalog has one.
fn exact_entry<'a>(models: &'a ModelsFile, model: &str) -> Option<&'a ModelEntry> {
    models.models.get(model)
}

/// Entries whose fully qualified id ends with `.<model>` or `/<model>`.
fn suffix_entries<'a>(models: &'a ModelsFile, model: &str) -> Vec<&'a ModelEntry> {
    let dotted = format!(".{model}");
    let slashed = format!("/{model}");
    models
        .models
        .iter()
        .filter(|(id, _)| id.ends_with(&dotted) || id.ends_with(&slashed))
        .map(|(_, entry)| entry)
        .collect()
}

/// Declared context window for `model`, or `None` when no catalog row declares one.
///
/// A catalog row for the same id the model router uses ([`routed_provider_alias`]: provider and alias). A
/// row keyed by the raw id, `provider/alias`, or the alias itself wins. There is no family default: a window
/// that no catalog row declares stays `None`.
pub fn context_window_for(model: &str) -> Option<u64> {
    if model.is_empty() {
        return None;
    }
    let models = load_catalog();
    declared_window(&models, model).or_else(|| declared_window_for_routed_id(&models, model))
}

/// Catalog window for the id the router actually sends.
///
/// [`routed_provider_alias`] splits `provider/alias:effort`. A models.toml row is often keyed by the alias
/// (`anthropic.claude-opus-4.6`) or by `provider/alias`, while the turn still holds the raw id. Exact and
/// suffix lookup on the raw string miss that row. This looks up those routed keys and nothing else, so a
/// substring family default cannot override a configured window.
fn declared_window_for_routed_id(models: &ModelsFile, model: &str) -> Option<u64> {
    let (provider, alias) = routed_provider_alias(model);
    if alias.is_empty() {
        return None;
    }
    if let Some(provider) = provider.as_deref() {
        let qualified = format!("{provider}/{alias}");
        if qualified != model
            && let Some(window) = declared_window(models, &qualified)
        {
            return Some(window);
        }
    }
    if alias != model {
        return declared_window(models, &alias);
    }
    None
}

/// Provider before the first slash (absent when empty), and the alias after it up to an optional known
/// effort suffix. With no slash the whole input is the alias.
fn routed_provider_alias(raw: &str) -> (Option<String>, String) {
    let raw = raw.trim();
    let (provider, model) = match raw.split_once('/') {
        Some((provider, model)) => {
            let provider = provider.trim();
            (if provider.is_empty() { None } else { Some(provider.to_string()) }, model)
        }
        None => (None, raw),
    };
    let alias = match model.split_once(':') {
        Some((alias, effort))
            if ["off", "low", "medium", "high", "xhigh", "max"]
                .iter()
                .any(|level| effort.trim().eq_ignore_ascii_case(level)) =>
        {
            alias
        }
        _ => model,
    };
    (provider, alias.trim().to_string())
}

/// A zero `context_window` counts as undeclared, matching the omp catalog parser this replaced: a row that
/// declares no usable window must not be reported as one.
fn declared_window(models: &ModelsFile, model: &str) -> Option<u64> {
    if let Some(window) = exact_entry(models, model)
        .and_then(|entry| entry.context_window)
        .filter(|window| *window > 0)
    {
        return Some(window);
    }
    suffix_entries(models, model)
        .into_iter()
        .filter_map(|entry| entry.context_window)
        .filter(|window| *window > 0)
        .min()
}
