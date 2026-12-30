//! The unknown-key walk over one settings layer. The load (`parse_layer`) drops the keys this build
//! does not know and names each one; the write path (`write_document`) drops them from the copy it
//! checks, so a file with such keys still takes a `config set` and keeps them in its text.

use std::path::Path;

use crate::{actions, balance, chan, fx, lookup, lsp, magic, pretty, registry, remote, task};

/// Removes every key `Settings` does not know from `table` and returns one warning per key,
/// naming the file and the dotted key. [`registry`] names every key the runtime reads, so a key
/// the registry names nothing under, and that is not a row of a table in [`NAMED_ROWS`], is
/// unknown. A key the registry names with the wrong shape is left alone: `check_layer` reports it
/// as the error it is.
pub(crate) fn drop_unknown_keys(path: &Path, table: &mut toml::Table) -> Vec<String> {
    unknown_keys(table)
        .into_iter()
        .map(|segments| {
            format!(
                "warning: {}: unknown settings key `{}` ignored",
                path.display(),
                segments.join(".")
            )
        })
        .collect()
}

/// Removes every unknown key from `table` and returns each one as its path segments, the TOML keys
/// from the top. A literal quoted key `"a.b"` and the nested `a` then `b` both read `a.b` dotted,
/// so only the segments tell them apart.
pub(crate) fn unknown_keys(table: &mut toml::Table) -> Vec<Vec<String>> {
    let mut unknown = Vec::new();
    scan_keys(&[], table, &mut unknown);
    unknown
}

/// Tables whose rows the user names, with the keys one row holds. A row name is not a registry
/// id, so the keys inside a row are the only part of the settings file [`registry`] does not name:
/// every other table the user names rows in is one registry id for the whole table, and its rows
/// take any name. Only the tables this module's groups own are listed here.
const NAMED_ROWS: &[(&str, &[&str])] = &[
    ("lsp.servers", lsp::SERVER_FIELDS),
    ("balance.modelServers", balance::MODEL_SERVER_FIELDS),
    ("balance.inference", balance::INFERENCE_FIELDS),
    ("machines", remote::MACHINE_FIELDS),
    ("magicKeywords.words", magic::WORD_FIELDS),
    ("fxPresets", fx::PRESET_FIELDS),
    ("task.presets", task::PRESET_FIELDS),
    ("chan.accounts", chan::ACCOUNT_FIELDS),
    ("pretty.commands", pretty::COMMAND_FIELDS),
    ("actions.list", actions::ACTION_FIELDS),
];

/// Walks one table, dropping every key the registry names nothing under. A table the registry
/// names keys under is walked, a row of a table in [`NAMED_ROWS`] keeps its row keys and drops the
/// rest, and a table the registry names as one id is kept whole, its rows being the user's to
/// name. Anything else goes whole, so an unknown table is one warning, not one per leaf.
fn scan_keys(prefix: &[String], table: &mut toml::Table, unknown: &mut Vec<Vec<String>>) {
    table.retain(|key, value| {
        let mut path = prefix.to_vec();
        path.push(key.to_owned());
        // The registry names its keys dotted, so the lookups below test the dotted text.
        let dotted = path.join(".");
        if let Some(keys) = row_keys(&dotted) {
            if let toml::Value::Table(rows) = value {
                drop_row_keys(&path, rows, keys, unknown);
            }
            return true;
        }
        if lookup(&dotted).is_some() {
            return true;
        }
        if named_below(&dotted) {
            if let toml::Value::Table(child) = value {
                scan_keys(&path, child, unknown);
            }
            return true;
        }
        unknown.push(path);
        false
    });
}

/// Drops every key of every `rows` table that the row key list does not hold, one warning per key.
fn drop_row_keys(path: &[String], rows: &mut toml::Table, keys: &[&str], unknown: &mut Vec<Vec<String>>) {
    for (row, value) in rows.iter_mut() {
        let Some(fields) = value.as_table_mut() else {
            continue;
        };
        fields.retain(|key, _| {
            let known = keys.contains(&key);
            if !known {
                let mut hit = path.to_vec();
                hit.push(row.to_owned());
                hit.push(key.to_owned());
                unknown.push(hit);
            }
            known
        });
    }
}

/// The row keys of the user-named table `dotted`, or `None` when it is not one.
fn row_keys(dotted: &str) -> Option<&'static [&'static str]> {
    NAMED_ROWS
        .iter()
        .find_map(|(table, keys)| (*table == dotted).then_some(*keys))
}

/// True when the registry names a key under the dotted `id`, so the table it names holds keys this
/// module knows and is walked rather than dropped.
fn named_below(id: &str) -> bool {
    registry().iter().any(|meta| {
        meta.id
            .strip_prefix(id)
            .is_some_and(|rest| rest.starts_with('.'))
    })
}
