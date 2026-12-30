//! What `frank config set` says of a written value that is not in force: each key is read back as the next
//! command loads it, and a layer that still wins over the written file is named with its value.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use frank_runtime::runtime::setup::Setup;
use frank_settings::config_api::{self, ConfigChange, SetResult};
use frank_settings::{Layer, Origin};
use serde_json::Value;

/// One entry per change of `result`, in its order: `not in force: <layer> sets <leaf> = <value>` when another
/// layer's value wins over a written one, else `None`. The files are written or planned by now, so a setup
/// that does not load is a warning on stderr, not a failed write. `trust_override` is the `--approve` or
/// `--no-approve` flag of the write, which the read-back takes as its own.
pub(super) fn notes(setup: &Setup, result: &SetResult, trust_override: Option<bool>) -> Vec<Option<String>> {
    let read: Result<Vec<Option<String>>> = next_setup(setup, result, trust_override).and_then(|next| {
        let in_force = next.loaded.leaves();
        result.changes.iter().map(|change| note(&next, &in_force, change)).collect()
    });
    read.unwrap_or_else(|error| {
        eprintln!("frank: cannot read back the values in force: {error:#}");
        vec![None; result.changes.len()]
    })
}

/// The setup the next command loads: the files, read again. A dry run has written none of them, so its
/// candidate stands in for them, under the profile the candidate selects.
fn next_setup(setup: &Setup, result: &SetResult, trust_override: Option<bool>) -> Result<Setup> {
    let mut next = Setup::read_in(setup.cwd.clone(), trust_override)?;
    if result.dry_run
        && let Some(candidate) = &result.candidate
    {
        next.loaded = candidate.clone();
        match next.profile_override.clone() {
            Some(name) => next.override_profile(Some(name))?,
            None => next.layer()?,
        }
    }
    Ok(next)
}

/// The note for one change. It lists each written leaf another layer's value wins over, with that layer and
/// value; a written empty table lists the leaves other layers set below it. `in_force` is
/// [`frank_settings::Loaded::leaves`] of `next`.
fn note(next: &Setup, in_force: &BTreeMap<String, String>, change: &ConfigChange) -> Result<Option<String>> {
    let file = Path::new(&change.file);
    let mut written = Vec::new();
    written_leaves(&change.key, &change.new, &mut written)?;
    let mut lost = Vec::new();
    for (key, value) in &written {
        let below = format!("{key}.");
        for (leaf, now) in in_force.iter().filter(|(leaf, _)| *leaf == key || leaf.starts_with(&below)) {
            let from_other_layer = match next.loaded.origin(leaf) {
                None => false,
                Some(Origin::File(path)) => path != file,
                Some(_) => true,
            };
            if from_other_layer && !covers(leaf, now, value) {
                let layer = config_api::source_label(&next.loaded, &next.agent_dir, &next.global_file, leaf);
                lost.push(format!("{layer} sets {leaf} = {now}"));
            }
        }
    }
    Ok((!lost.is_empty()).then(|| format!("not in force: {}", lost.join("; "))))
}

/// Lists each leaf of `value` under `key` with its TOML text, as [`frank_settings::Loaded::leaves`] does. An
/// empty table is its own leaf.
fn written_leaves(key: &str, value: &Value, leaves: &mut Vec<(String, String)>) -> Result<()> {
    match value {
        Value::Object(fields) if !fields.is_empty() => {
            for (name, field) in fields {
                written_leaves(&format!("{key}.{name}"), field, leaves)?;
            }
        }
        _ => leaves.push((key.to_owned(), toml::Value::try_from(expanded(value))?.to_string())),
    }
    Ok(())
}

/// `value` with its `$VAR` bindings expanded, as a loaded layer holds them. No `!command` runs.
fn expanded(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(
            frank_settings::resolve(text, Layer::Project, Duration::ZERO).unwrap_or_else(|_| text.clone()),
        ),
        Value::Array(items) => Value::Array(items.iter().map(expanded).collect()),
        other => other.clone(),
    }
}

/// Whether the written value of `leaf` is in force. A profile adds to the layered `tools.deny`, so a written
/// deny list is in force once every item of it is in the list; an empty one asks for no denied tool, so it is
/// not. A profile replaces every other list, so those must be the same value.
fn covers(leaf: &str, now: &str, written: &str) -> bool {
    same_value(now, written)
        || leaf == "tools.deny"
            && matches!(
                (array(now), array(written)),
                (Some(now), Some(written))
                    if !written.is_empty() && written.iter().all(|item| now.contains(item))
            )
}

/// The items of a TOML array text, or `None` when `text` is not an array.
fn array(text: &str) -> Option<Vec<toml::Value>> {
    match format!("v = {text}").parse::<toml::Table>().ok()?.remove("v")? {
        toml::Value::Array(items) => Some(items),
        _ => None,
    }
}

/// Whether two TOML texts hold one value: a number key may read `1` in one file and `1.0` in another.
fn same_value(now: &str, written: &str) -> bool {
    if now == written {
        return true;
    }
    match (now.parse::<i128>(), written.parse::<i128>()) {
        (Ok(now), Ok(written)) => now == written,
        _ => matches!((now.parse::<f64>(), written.parse::<f64>()), (Ok(now), Ok(written)) if now == written),
    }
}
