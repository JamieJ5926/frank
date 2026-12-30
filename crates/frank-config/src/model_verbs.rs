//! The text edits behind `frank config models add|edit|price|rm`. Each function takes the text of
//! `models.toml` and returns the edited text with the changes it made; [`write`] puts the text in
//! place. A row is found by its `provider` and `id` fields, the way `model_row` writes them.

use std::path::Path;

use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, TableLike, Value};

use crate::model_row::inline_nested;

/// A field a verb changed: its key, and its TOML text before and after (`(absent)` when unset).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub key: String,
    pub old: String,
    pub new: String,
}

/// The edited text and the changes that made it.
#[derive(Debug)]
pub struct Edited {
    pub text: String,
    pub changes: Vec<Change>,
}

/// The text of `path`. A missing file reads as empty.
pub fn read(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!(
            "cannot read models file \"{}\": {error}",
            path.display()
        )),
    }
}

/// Serialize catalog writers on a stable sibling: durable writes replace the file itself.
/// Hold this from the source read through publication, as for the roots registry.
pub fn lock(path: &Path) -> Result<std::fs::File, String> {
    // Follow a symlink as durable_write does, so aliases of one catalog share one lock.
    let target = frank_fs::durable_write::resolve_write_target(path)
        .map_err(|error| format!("cannot resolve {}: {error}", path.display()))?;
    let mut name = target.as_os_str().to_owned();
    name.push(".lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(std::path::PathBuf::from(name))
        .map_err(|error| format!("cannot open lock for {}: {error}", target.display()))?;
    file.lock().map_err(|error| format!("cannot lock {}: {error}", target.display()))?;
    Ok(file)
}

/// Publish a checked edit under [`lock`], checking also for changes by external editors.
pub fn publish(path: &Path, old: &str, text: &str) -> Result<Option<std::path::PathBuf>, String> {
    if read(path)? != old {
        return Err(format!(
            "{} changed since it was read; nothing was written",
            path.display()
        ));
    }
    let backup = crate::model_row::backup(path)?;
    write(path, text)?;
    Ok(backup)
}

/// Puts `text` in `path` in one durable write.
pub fn write(path: &Path, text: &str) -> Result<(), String> {
    frank_fs::durable_write::durable_write(path, text.as_bytes())
        .map_err(|error| format!("cannot write models file \"{}\": {error:#}", path.display()))
}

/// A unified diff from `old` to `new`, labelled with `path`: the changed lines alone, with no context.
pub fn diff(path: &Path, old: &str, new: &str) -> String {
    let label = path.display().to_string();
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(0)
        .header(&label, &label)
        .to_string()
}

/// Appends `row` as a `[[models]]` table. A row that already names `provider` and `id` is refused.
pub fn add(
    text: &str,
    path: &Path,
    provider: &str,
    id: &str,
    row: &toml::Table,
) -> Result<Edited, String> {
    let mut doc = parse(text, path)?;
    let array = models_array(&mut doc)?;
    if position(array, provider, id).is_some() {
        return Err(format!("{provider}/{id} is already in {}", path.display()));
    }
    array.push(table_of(row)?);
    Ok(Edited {
        text: doc.to_string(),
        changes: vec![Change {
            key: "row".to_owned(),
            old: "(absent)".to_owned(),
            new: format!("{provider}/{id}"),
        }],
    })
}

/// Sets each `(key, value)` on the row `provider/id`. A key `cost.input` sets `input` inside the
/// `cost` table. A row the file lacks is appended with only `provider` and `id`: `load_merged`
/// lays its fields over the shipped row it names.
pub fn set(
    text: &str,
    path: &Path,
    provider: &str,
    id: &str,
    fields: &[(String, toml::Value)],
) -> Result<Edited, String> {
    let mut doc = parse(text, path)?;
    let array = models_array(&mut doc)?;
    let at = match position(array, provider, id) {
        Some(at) => at,
        None => {
            let mut overlay = Table::new();
            overlay.insert("provider", Item::Value(Value::from(provider)));
            overlay.insert("id", Item::Value(Value::from(id)));
            array.push(overlay);
            array.len() - 1
        }
    };
    let row = array
        .get_mut(at)
        .ok_or_else(|| format!("{}: row {at} is missing", path.display()))?;
    let mut changes = Vec::new();
    for (key, value) in fields {
        let (parent, leaf) = match key.split_once('.') {
            Some((parent, leaf)) => (Some(parent), leaf),
            None => (None, key.as_str()),
        };
        let scope: &mut dyn TableLike = match parent {
            None => &mut *row,
            Some(parent) => {
                if !row.contains_key(parent) {
                    row.insert(parent, Item::Table(Table::new()));
                }
                row.get_mut(parent)
                    .and_then(Item::as_table_like_mut)
                    .ok_or_else(|| format!("{key}: {parent} is not a table"))?
            }
        };
        let item = to_item(value)?;
        let old = scope
            .get(leaf)
            .map_or_else(|| "(absent)".to_owned(), |item| item.to_string().trim().to_owned());
        let new = item.to_string().trim().to_owned();
        if old != new {
            changes.push(Change {
                key: key.clone(),
                old,
                new,
            });
        }
        scope.insert(leaf, item);
    }
    Ok(Edited {
        text: doc.to_string(),
        changes,
    })
}

/// Removes the row `provider/id` from the file. Returns the edit and the removed row's text, for
/// the caller to keep. A row the file does not hold is an error.
pub fn remove(
    text: &str,
    path: &Path,
    provider: &str,
    id: &str,
) -> Result<(Edited, String), String> {
    let mut doc = parse(text, path)?;
    let array = models_array(&mut doc)?;
    let at = position(array, provider, id)
        .ok_or_else(|| format!("{provider}/{id} is not a row of {}", path.display()))?;
    let removed = array
        .get(at)
        .map(Table::to_string)
        .ok_or_else(|| format!("{}: row {at} is missing", path.display()))?;
    array.remove(at);
    let edited = Edited {
        text: doc.to_string(),
        changes: vec![Change {
            key: "row".to_owned(),
            old: format!("{provider}/{id}"),
            new: "(removed)".to_owned(),
        }],
    };
    Ok((edited, removed))
}

fn parse(text: &str, path: &Path) -> Result<DocumentMut, String> {
    text.parse::<DocumentMut>()
        .map_err(|error| format!("cannot parse models file \"{}\": {error}", path.display()))
}

/// The `[[models]]` array, made when the file has none (or an empty inline `models = []`).
fn models_array(doc: &mut DocumentMut) -> Result<&mut ArrayOfTables, String> {
    let empty_inline = doc
        .get("models")
        .and_then(Item::as_value)
        .and_then(Value::as_array)
        .is_some_and(|array| array.is_empty());
    if !doc.contains_key("models") || empty_inline {
        doc["models"] = Item::ArrayOfTables(ArrayOfTables::new());
    }
    doc["models"]
        .as_array_of_tables_mut()
        .ok_or_else(|| "models must be an array of tables".to_owned())
}

fn position(array: &ArrayOfTables, provider: &str, id: &str) -> Option<usize> {
    array.iter().position(|row| {
        row.get("provider").and_then(Item::as_str) == Some(provider)
            && row.get("id").and_then(Item::as_str) == Some(id)
    })
}

/// A `toml::Table` row as a `[[models]]` table, with its nested tables kept inline.
fn table_of(row: &toml::Table) -> Result<Table, String> {
    let text = toml::to_string(row).map_err(|error| format!("encoding catalog row: {error}"))?;
    let mut table = text
        .parse::<DocumentMut>()
        .map_err(|error| format!("encoding catalog row: {error}"))?
        .into_table();
    inline_nested(&mut table);
    Ok(table)
}

/// One TOML value as an edit item. A table becomes an inline table, so it stays on its row's line.
fn to_item(value: &toml::Value) -> Result<Item, String> {
    let mut wrapper = toml::Table::new();
    wrapper.insert("v".to_owned(), value.clone());
    let text = toml::to_string(&wrapper).map_err(|error| format!("encoding value: {error}"))?;
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|error| format!("encoding value: {error}"))?;
    let item = doc
        .remove("v")
        .ok_or_else(|| "encoding value: no value".to_owned())?;
    Ok(match item {
        Item::Table(table) => Item::Value(Value::InlineTable(table.into_inline_table())),
        other => other,
    })
}
