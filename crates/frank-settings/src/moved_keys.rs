//! Refusals for settings keys that moved, were renamed or were removed. A stale layer fails the load
//! here, before the unknown-key drop could hide the key as a warning.

use std::path::Path;

use anyhow::{Result, bail};

use super::{REMOVED_KEYS, dotted, remove_dotted};

/// Settings keys that moved out of settings.toml, each with its new home. A layer that still holds
/// one fails the load, before the unknown-key drop could hide it as a warning.
const MOVED_KEYS: &[(&str, &str)] = &[("chat.topbar.style", "topbar.style")];

/// A row key that was renamed to `panel`: a `task.presets` row or a `priority` level still holding the old key is refused, naming the new one.
const RENAMED_ROW_KEYS: &[(&str, &str, &str)] = &[
    ("task.presets", "reviewers", "use panel (catalog ids, each optionally id@level)"),
    ("priority", "reviewers", "use panel (on or off)"),
];

/// Rejects a moved or removed settings key, naming its new home or its removal.
pub(super) fn check_moved_keys(path: &Path, layer: &mut toml::Table) -> Result<()> {
    for (id, home) in MOVED_KEYS {
        if dotted(layer, id).is_some() {
            bail!(
                "{}: {id} moved to the theme key {home}; set {home} in a theme file (strip and bars are built in) and remove {id} from this file",
                path.display()
            );
        }
    }
    for (table, key, guidance) in RENAMED_ROW_KEYS {
        let Some(toml::Value::Table(rows)) = dotted(layer, table) else {
            continue;
        };
        for (row, fields) in rows {
            if fields.as_table().is_some_and(|fields| fields.contains_key(*key)) {
                bail!(
                    "{}: {table}.{row}.{key} was removed: {guidance}; remove {table}.{row}.{key} from this file",
                    path.display()
                );
            }
        }
    }
    for (id, why, tolerated) in REMOVED_KEYS {
        if let Some(value) = dotted(layer, id) {
            if value.to_string() == *tolerated {
                remove_dotted(layer, id);
                continue;
            }
            bail!(
                "{}: {id} was removed: {why}; remove {id} from this file (found {value})",
                path.display()
            );
        }
    }
    Ok(())
}
