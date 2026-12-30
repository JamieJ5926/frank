//! `frank profile new|set|unset`: edits one profile's `profile.toml` through `frank_loader::write`, which
//! changes only the lines it owns. A value is vetted before the file is touched: a setting goes through
//! the settings-key check, a model or playbook row through the model catalog. The written file is then
//! reloaded, and the edit is reverted if the profile no longer loads.
//!
//! Source: `frank-loader/src/write.rs` (the line-preserving atomic edit); `frank-coding/src/settings.rs`
//! (`validate_patch`, the settings-key check); `frank-coding/src/generation.rs` (`Catalog::find`, the
//! model check).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use frank_runtime::generation::Catalog;
use frank_settings::validate_patch;
use frank_loader::profile::{DEFAULT_PROFILE, PROFILE_FILE, PROFILES_DIR, Profiles, SettingsPatch};
use frank_loader::write::{self, Target, Value};

/// The profile key a `set` or `unset` names: `models.ROLE`, `playbooks.NAME`, or a dotted settings key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Setting(String),
    Model(String),
    Playbook(String),
}

impl Key {
    pub fn parse(text: &str) -> Key {
        if let Some(role) = text.strip_prefix("models.") {
            Key::Model(role.to_owned())
        } else if let Some(name) = text.strip_prefix("playbooks.") {
            Key::Playbook(name.to_owned())
        } else {
            Key::Setting(text.to_owned())
        }
    }

    pub fn label(&self) -> String {
        match self {
            Key::Setting(dotted) => dotted.clone(),
            Key::Model(role) => format!("models.{role}"),
            Key::Playbook(name) => format!("playbooks.{name}"),
        }
    }

    /// The key's path from the profile root, each part checked against the writer's key rule.
    fn location(&self) -> Result<Vec<String>> {
        let parts: Vec<String> = match self {
            Key::Setting(dotted) => std::iter::once("settings")
                .chain(dotted.split('.'))
                .map(str::to_owned)
                .collect(),
            Key::Model(role) => vec!["models".to_owned(), role.clone()],
            Key::Playbook(name) => vec!["playbooks".to_owned(), name.clone()],
        };
        for part in &parts {
            write::validate_key(part).map_err(anyhow::Error::msg)?;
        }
        Ok(parts)
    }
}

/// Creates `profiles/NAME/profile.toml`, extending `from` (default `default`), and returns its path.
pub fn new(agent_dir: &Path, seed: &Path, name: &str, from: Option<&str>) -> Result<PathBuf> {
    check_name(name)?;
    if is_shipped(seed, name) {
        bail!("`{name}` is a shipped profile; pick another name");
    }
    let dir = profile_dir(agent_dir, name);
    if dir.exists() {
        bail!("profile `{name}` already exists at {}", dir.display());
    }
    let parent = from.unwrap_or(DEFAULT_PROFILE);
    check_name(parent)?;
    let profiles = Profiles::load(agent_dir, seed);
    if !profiles.all().any(|p| p.name == parent) || profiles.error(parent).is_some() {
        let known: Vec<String> = profiles.all().map(|p| p.name.to_string()).collect();
        bail!(
            "no loadable profile `{parent}` to extend; known profiles: {}",
            known.join(", ")
        );
    }

    let file = dir.join(PROFILE_FILE);
    let text = format!(
        "# Profile `{name}`, extending `{parent}`. Set keys with `frank profile set`.\n\
         extends = \"{parent}\"\n\n[models]\n\n[playbooks]\n\n[settings]\n"
    );
    write::commit(&file, &text).map_err(anyhow::Error::msg)?;
    if Profiles::load(agent_dir, seed).error(name).is_some() {
        fs::remove_dir_all(&dir)?;
        bail!("profile `{name}` did not load from its new template; removed it");
    }
    Ok(file)
}

/// Sets `key` to `value` in profile `name` and returns the file it wrote.
pub fn set(agent_dir: &Path, seed: &Path, name: &str, key: &Key, value: &str) -> Result<PathBuf> {
    let path = profile_file(agent_dir, seed, name)?;
    let location = key.location()?;
    let candidate = choose(agent_dir, name, &path, key, value)?;
    let original = read(&path)?;
    let (section, bare) = split(&location);
    let edit = Value::Toml(candidate.clone());
    let next = write::preview(
        &Target::Toml {
            path: &path,
            section: Some(section.as_str()),
        },
        bare,
        Some(&edit),
    )
    .map_err(anyhow::Error::msg)?;
    let parsed: toml::Table = next
        .parse()
        .with_context(|| format!("the edit to {} is not valid TOML", path.display()))?;
    if leaf(&parsed, &location) != Some(&candidate) {
        bail!(
            "the edit to {} did not set `{}`",
            path.display(),
            key.label()
        );
    }
    commit_checked(agent_dir, seed, name, &path, &original, &next)?;
    Ok(path)
}

/// Removes `key` from profile `name` and returns the file it wrote.
pub fn unset(agent_dir: &Path, seed: &Path, name: &str, key: &Key) -> Result<PathBuf> {
    let path = profile_file(agent_dir, seed, name)?;
    let location = key.location()?;
    let original = read(&path)?;
    let (section, bare) = split(&location);
    let next = write::preview(
        &Target::Toml {
            path: &path,
            section: Some(section.as_str()),
        },
        bare,
        None,
    )
    .map_err(anyhow::Error::msg)?;
    let parsed: toml::Table = next
        .parse()
        .with_context(|| format!("the edit to {} is not valid TOML", path.display()))?;
    if leaf(&parsed, &location).is_some() {
        bail!(
            "the edit to {} did not unset `{}`",
            path.display(),
            key.label()
        );
    }
    commit_checked(agent_dir, seed, name, &path, &original, &next)?;
    Ok(path)
}

/// The value to write, the first candidate that passes its check. A refusal names the last candidate's
/// problem, since that is the most literal reading of the input.
fn choose(agent_dir: &Path, name: &str, path: &Path, key: &Key, text: &str) -> Result<toml::Value> {
    match key {
        Key::Setting(dotted) => {
            let mut refusal = None;
            for candidate in setting_candidates(text) {
                match vet_setting(name, path, dotted, &candidate) {
                    Ok(()) => return Ok(candidate),
                    Err(error) => refusal = Some(error),
                }
            }
            Err(refusal.unwrap_or_else(|| anyhow::anyhow!("no value to write")))
        }
        Key::Model(_) | Key::Playbook(_) => {
            let rows = list_rows(text);
            let catalog = Catalog::load(agent_dir).context("loading the model catalog")?;
            for row in rows.iter().filter(|row| !row.starts_with('@')) {
                catalog
                    .find(row)
                    .with_context(|| format!("`{row}` is not a model in the catalog"))?;
            }
            // One row is written as a plain string; two or more stay an array.
            if let [row] = rows.as_slice() {
                return Ok(toml::Value::String(row.clone()));
            }
            Ok(toml::Value::Array(
                rows.into_iter().map(toml::Value::String).collect(),
            ))
        }
    }
}

/// `text` read as a TOML value (so `true` and `3` keep their type), then as a plain string.
fn setting_candidates(text: &str) -> Vec<toml::Value> {
    let mut candidates = Vec::new();
    if let Some(parsed) = parse_value(text) {
        candidates.push(parsed);
    }
    candidates.push(toml::Value::String(text.to_owned()));
    candidates
}

/// The rows a model or playbook value names: a TOML string or an array of strings, otherwise the
/// text itself as one row.
fn list_rows(text: &str) -> Vec<String> {
    match parse_value(text) {
        Some(toml::Value::String(row)) => vec![row],
        Some(toml::Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .unwrap_or_else(|| vec![text.to_owned()]),
        _ => vec![text.to_owned()],
    }
}

fn parse_value(text: &str) -> Option<toml::Value> {
    format!("value = {text}")
        .parse::<toml::Table>()
        .ok()?
        .remove("value")
}

fn vet_setting(name: &str, path: &Path, dotted: &str, value: &toml::Value) -> Result<()> {
    let patch = SettingsPatch {
        profile: name.to_owned(),
        file: path.display().to_string(),
        table: nest(dotted, value.clone()),
    };
    let (_, problems) = validate_patch(&patch);
    match problems.into_iter().next() {
        Some(problem) => bail!("{problem}"),
        None => Ok(()),
    }
}

/// `dotted = value` as nested tables, the shape `SettingsPatch` carries.
fn nest(dotted: &str, value: toml::Value) -> toml::Table {
    let mut parts: Vec<&str> = dotted.split('.').collect();
    let leaf_key = parts.pop().unwrap_or("");
    let mut table = toml::Table::new();
    table.insert(leaf_key.to_owned(), value);
    for part in parts.into_iter().rev() {
        let mut outer = toml::Table::new();
        outer.insert(part.to_owned(), toml::Value::Table(table));
        table = outer;
    }
    table
}

/// Splits a location into its TOML section (`settings.compaction`) and its bare key (`summary`).
fn split(location: &[String]) -> (String, &str) {
    let (bare, section) = location
        .split_last()
        .expect("a location always has a section and a key");
    (section.join("."), bare.as_str())
}

/// The value at `location` in a parsed profile.
fn leaf<'a>(table: &'a toml::Table, location: &[String]) -> Option<&'a toml::Value> {
    let (bare, section) = location.split_last()?;
    let mut current = table;
    for part in section {
        current = current.get(part)?.as_table()?;
    }
    current.get(bare)
}

/// Writes `next`, then reloads the profile; a profile that no longer loads gets its old text back.
fn commit_checked(
    agent_dir: &Path,
    seed: &Path,
    name: &str,
    path: &Path,
    original: &str,
    next: &str,
) -> Result<()> {
    write::commit(path, next).map_err(anyhow::Error::msg)?;
    if Profiles::load(agent_dir, seed).error(name).is_some() {
        write::commit(path, original).map_err(anyhow::Error::msg)?;
        bail!(
            "the edit leaves profile `{name}` unloadable; reverted {}",
            path.display()
        );
    }
    Ok(())
}

/// The profile's own `profile.toml`. A shipped profile with no folder of its own is refused, since
/// there is no file to write into.
fn profile_file(agent_dir: &Path, seed: &Path, name: &str) -> Result<PathBuf> {
    check_name(name)?;
    let path = profile_dir(agent_dir, name).join(PROFILE_FILE);
    if !path.is_file() {
        if is_shipped(seed, name) {
            bail!(
                "`{name}` is a shipped profile with no file to edit; run `frank profile new NAME --from {name}`"
            );
        }
        bail!(
            "no profile `{name}` at {}; create it with `frank profile new {name}`",
            path.display()
        );
    }
    Ok(path)
}

fn profile_dir(agent_dir: &Path, name: &str) -> PathBuf {
    agent_dir.join(PROFILES_DIR).join(name)
}

fn is_shipped(seed: &Path, name: &str) -> bool {
    Profiles::seed(seed).all().any(|p| p.name == name)
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        bail!("profile name `{name}` may use only letters, digits, `-` and `_`");
    }
    Ok(())
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))
}
