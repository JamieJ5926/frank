//! `frank profile list` and `frank profile show [NAME]`: every profile with the active one marked,
//! and the model that wins for each role under one profile. The table is
//! `frank_runtime::profile_table`, the one the chat's `/profile` prints too.
//!
//! Source: old Frank `crates/frank_chat/src/profile.rs` (the profile listing) at earlier Frank release
//! 362917b0; oh-my-pi `cli/profile-bootstrap.ts` for the per-role view.

use std::collections::BTreeMap;

use crate::profile_edit::{self, Key};
use anyhow::{Result, bail};
use frank_runtime::generation;
use frank_runtime::profile_table;
use frank_runtime::runtime::setup::Setup;
use frank_runtime::runtime::setup::listing;
use frank_settings::assets;
use frank_loader::Seats;
use frank_loader::profile::{SettingsPatch, seed_piece_paths};

/// Prints every profile, one line each: `*` for the active one, the name, its folder and its
/// role-row count.
pub fn list(trust_override: Option<bool>) -> Result<()> {
    print!("{}", list_text(trust_override)?);
    Ok(())
}

/// Prints the table for profile `name`, or for the active profile when none is named.
pub fn show(name: Option<&str>, trust_override: Option<bool>) -> Result<()> {
    println!("{}", show_text(name, trust_override)?);
    Ok(())
}

/// Creates profile `name` extending `from` (default `default`), then prints where it went.
pub fn new(name: &str, from: Option<&str>, trust_override: Option<bool>) -> Result<()> {
    let setup = Setup::load(trust_override)?;
    let seed = assets::seed_dir(&setup.loaded.settings)?;
    let file = profile_edit::new(&setup.agent_dir, &seed, name, from)?;
    println!("Created profile `{name}` at {}", file.display());
    Ok(())
}

/// Sets `key` in profile `name`, then prints the value the profile now gives it.
pub fn set(name: &str, key: &str, value: &str, trust_override: Option<bool>) -> Result<()> {
    let key = Key::parse(key);
    let setup = Setup::load(trust_override)?;
    let seed = assets::seed_dir(&setup.loaded.settings)?;
    profile_edit::set(&setup.agent_dir, &seed, name, &key, value)?;
    print_effective(name, &key, trust_override, false)
}

/// Removes `key` from profile `name`, then prints what the profile now gives it.
pub fn unset(name: &str, key: &str, trust_override: Option<bool>) -> Result<()> {
    let key = Key::parse(key);
    let setup = Setup::load(trust_override)?;
    let seed = assets::seed_dir(&setup.loaded.settings)?;
    profile_edit::unset(&setup.agent_dir, &seed, name, &key)?;
    print_effective(name, &key, trust_override, true)
}

/// Prints an edited key as profile `name` now holds it: a setting's effective value, or the
/// profile's own models or playbooks row.
fn print_effective(name: &str, key: &Key, trust_override: Option<bool>, removed: bool) -> Result<()> {
    frank_settings::set_profile_override(Some(name.to_owned()))?;
    let setup = Setup::load(trust_override)?;
    match key {
        Key::Setting(dotted) => {
            let rows = listing::rows(&setup)?;
            match rows.iter().find(|row| row.id == *dotted) {
                Some(row) => println!("{}", listing::line(row)),
                None => println!("`{dotted}` is not a setting"),
            }
        }
        Key::Model(role) => {
            let profiles = setup.profiles();
            let rows = profiles
                .all()
                .find(|p| p.name == name)
                .and_then(|p| p.models.get(role));
            match rows {
                Some(rows) => println!("models.{role} = {}", rows.join(", ")),
                None if removed => println!("removed models.{role} from profile `{name}`"),
                None => println!("models.{role} is not set in profile `{name}`"),
            }
        }
        Key::Playbook(playbook) => {
            let profiles = setup.profiles();
            let rows = profiles
                .all()
                .find(|p| p.name == name)
                .and_then(|p| p.playbooks.get(playbook));
            match rows {
                Some(rows) => println!("playbooks.{playbook} = {}", rows.join(", ")),
                None if removed => println!("removed playbooks.{playbook} from profile `{name}`"),
                None => println!("playbooks.{playbook} is not set in profile `{name}`"),
            }
        }
    }
    Ok(())
}

/// The `frank profile list` report.
pub fn list_text(trust_override: Option<bool>) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let active = setup.selected_profile().name;
    Ok(profile_table::render_list(&profile_table::list(
        &setup.profiles(),
        &active,
    )))
}

/// The `frank profile show` report. A name no profile folder carries is an error, not a fallback
/// to `default`, so a mistyped name never prints the wrong table. A folder that did not load is
/// an error naming its problem, not a "no profile named" line.
pub fn show_text(name: Option<&str>, trust_override: Option<bool>) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    let profiles = setup.profiles();
    let selected = match name {
        Some(name) => {
            let name = name.trim();
            let known = profiles.all().any(|profile| profile.name == name);
            if !known {
                if let Some(error) = profiles.error(name) {
                    bail!("{error}");
                }
                if name != "default" {
                    bail!(
                        "no profile named `{name}`: `frank profile list` shows the profiles under {}",
                        setup.agent_dir.join("profiles").display()
                    );
                }
            }
            profiles.select(name)
        }
        None => setup.selected_profile(),
    };
    let catalog = frank_runtime::generation::Catalog::load(&setup.agent_dir)?;
    let seats = Seats::load_with(&setup.role_roots(), &generation::plugin_agent_dirs(&setup)?);
    let roles = profile_table::roles(
        &seats,
        &selected.profile,
        &setup.loaded.settings,
        &setup.app,
        &|row| catalog.find(row).is_ok(),
    );
    let mut text = profile_table::render(&selected.name, &roles);
    text.push_str(&format!("\nChain: {}", selected.profile.chain.join(" -> ")));
    let pieces = seed_piece_paths(&assets::seed_dir(&setup.loaded.settings)?, &selected.name);
    if !pieces.is_empty() {
        text.push_str("\nPieces:");
        for path in pieces {
            text.push_str(&format!("\n  {path}"));
        }
    }
    let settings = settings_block(&selected.profile.settings);
    if !settings.is_empty() {
        text.push('\n');
        text.push_str(&settings);
    }
    for diagnostic in &selected.diagnostics {
        text.push_str(&format!("\nwarning: {diagnostic}"));
    }
    Ok(text)
}

/// The `Settings:` block: each dotted key the chain's `[settings]` patches set, sorted, with the
/// profile whose patch set it last. Empty when no patch sets a key.
fn settings_block(patches: &[SettingsPatch]) -> String {
    let mut origins = BTreeMap::new();
    for patch in patches {
        fold_patch(&mut origins, "", &patch.table, &patch.profile);
    }
    if origins.is_empty() {
        return String::new();
    }
    let mut text = "Settings:".to_owned();
    for (key, (profile, value)) in &origins {
        text.push_str(&format!("\n  {key} = {value}  (profile:{profile})"));
    }
    text
}

/// Writes every leaf of `table` under `prefix` into `origins`, tagged with `profile`. A table
/// merges into what an earlier patch set under the same key, and a scalar replaces it, as the
/// settings layers do.
fn fold_patch<'a>(
    origins: &mut BTreeMap<String, (&'a str, &'a toml::Value)>,
    prefix: &str,
    table: &'a toml::Table,
    profile: &'a str,
) {
    for (key, value) in table {
        let dotted = if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        };
        if let toml::Value::Table(inner) = value {
            origins.remove(&dotted);
            fold_patch(origins, &dotted, inner, profile);
        } else {
            let below = format!("{dotted}.");
            origins.retain(|set, _| !set.starts_with(&below));
            origins.insert(dotted, (profile, value));
        }
    }
}
