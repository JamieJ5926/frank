//! One model row a command can write: a `modelRoles` string or a `[[models]]` catalog row.
//!
//! A settings row is applied by `frank_coding::settings::save_table_row` and `save_table_entry`,
//! the writer the Models tab uses. This module names the row, copies the file to
//! `<name>.bak-<unix seconds>` the way that tab does, and appends a catalog row. It does not
//! write `settings.toml` itself.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A row `frank config set` and `frank role set` can write.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelRow {
    /// One `[modelRoles]` string in a settings layer. `model` is the bare catalog id: an
    /// `id@level` value's level is the caller's to write as the role's `thinkingLevelsByRole` row.
    Role { role: String, model: String },
    /// One `[[models]]` row appended to `models.toml`.
    Catalog { row: toml::Table },
}

/// Parses `key` and `value` into a [`ModelRow`].
///
/// `modelRoles.<role>` takes a model id, optionally `id@level`: the row stores the bare id, and the
/// caller validates the level and writes it as `thinkingLevelsByRole.<role>`. `models` (also
/// `catalog`) takes a TOML table.
pub fn parse(key: &str, value: &str) -> Result<ModelRow, String> {
    if let Some(role) = key.strip_prefix("modelRoles.") {
        let role = one_name(role, key)?;
        let model = value.trim();
        if model.is_empty() {
            return Err(format!("`{key}` needs a model id"));
        }
        let model = match model.rsplit_once('@') {
            Some((id, level))
                if !id.is_empty() && !id.starts_with('@') && !level.is_empty() =>
            {
                id
            }
            _ => model,
        };
        return Ok(ModelRow::Role {
            role,
            model: model.to_owned(),
        });
    }
    if key == "models" || key == "catalog" {
        let row = parse_table(key, value)?;
        match row.get("id").and_then(toml::Value::as_str) {
            Some(id) if !id.is_empty() => {}
            _ => return Err(format!("`{key}` needs a non-empty string `id`")),
        }
        return Ok(ModelRow::Catalog { row });
    }
    Err(format!(
        "unknown row key `{key}`; use modelRoles.<role> or models"
    ))
}

pub(crate) fn inline_nested(table: &mut toml_edit::Table) {
    let keys: Vec<String> = table
        .iter()
        .filter(|(_, item)| item.is_table() || item.is_array_of_tables())
        .map(|(key, _)| key.to_owned())
        .collect();
    for key in keys {
        match table.remove(&key) {
            Some(toml_edit::Item::Table(inner)) => table.insert(
                &key,
                toml_edit::Item::Value(toml_edit::Value::InlineTable(inner.into_inline_table())),
            ),
            Some(toml_edit::Item::ArrayOfTables(tables)) => {
                let mut items = toml_edit::Array::new();
                for inner in tables {
                    items.push(inner.into_inline_table());
                }
                table.insert(&key, toml_edit::Item::Value(toml_edit::Value::Array(items)))
            }
            _ => continue,
        };
    }
}

fn one_name(name: &str, key: &str) -> Result<String, String> {
    if name.is_empty() || name.contains('.') {
        return Err(format!("`{key}` names one row, with no extra dot"));
    }
    Ok(name.to_owned())
}

pub fn parse_table(key: &str, value: &str) -> Result<toml::Table, String> {
    let trimmed = value.trim();
    if let Ok(table) = toml::from_str::<toml::Table>(trimmed) {
        return Ok(table);
    }
    let wrapped = format!("row = {trimmed}");
    if let Ok(mut table) = toml::from_str::<toml::Table>(&wrapped)
        && let Some(toml::Value::Table(entry)) = table.remove("row")
    {
        return Ok(entry);
    }
    // JSON is a subset of YAML, and frank-config already depends on serde_yaml (not serde_json).
    // Restrict the fallback to a braced JSON object so bare YAML mappings do not pass.
    if trimmed.starts_with('{')
        && let Ok(serde_yaml::Value::Mapping(map)) = serde_yaml::from_str::<serde_yaml::Value>(trimmed)
        && let Ok(table) = json_mapping_to_toml(map)
    {
        return Ok(table);
    }
    Err(format!("`{key}` value is not a TOML table"))
}

fn json_mapping_to_toml(map: serde_yaml::Mapping) -> Result<toml::Table, ()> {
    let mut table = toml::Table::new();
    for (key, value) in map {
        let serde_yaml::Value::String(key) = key else {
            return Err(());
        };
        table.insert(key, json_value_to_toml(value)?);
    }
    Ok(table)
}

fn json_value_to_toml(value: serde_yaml::Value) -> Result<toml::Value, ()> {
    Ok(match value {
        serde_yaml::Value::Null | serde_yaml::Value::Tagged(_) => return Err(()),
        serde_yaml::Value::Bool(b) => toml::Value::Boolean(b),
        serde_yaml::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                toml::Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                toml::Value::Float(f)
            } else {
                return Err(());
            }
        }
        serde_yaml::Value::String(s) => toml::Value::String(s),
        serde_yaml::Value::Sequence(seq) => toml::Value::Array(
            seq.into_iter().map(json_value_to_toml).collect::<Result<Vec<_>, _>>()?,
        ),
        serde_yaml::Value::Mapping(map) => toml::Value::Table(json_mapping_to_toml(map)?),
    })
}

/// Copies `file` to `<name>.bak-<unix seconds>` beside it, or `<name>.bak-<unix seconds>-N` when that name is taken.
/// A missing file needs no copy.
/// A failed copy is the error, and the caller writes nothing.
pub fn backup(file: &Path) -> Result<Option<PathBuf>, String> {
    match file.try_exists() {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", file.display())),
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    backup_at(file, secs).map(Some)
}

/// The copy `backup` makes, with the seconds passed in so a test can name a collision.
fn backup_at(file: &Path, secs: u64) -> Result<PathBuf, String> {
    let name = file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("cannot name a backup of {}", file.display()))?;
    let stem = format!("{name}.bak-{secs}");
    let mut dest = file.with_file_name(&stem);
    let mut suffix = 1;
    // Creating the name claims it, so a second backup in the same second takes `-1`, `-2` ...
    // instead of overwriting the first.
    loop {
        let mut claim = fs::OpenOptions::new();
        claim.write(true).create_new(true);
        // The placeholder is private until fs::copy sets the source's permissions.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut claim, 0o600);
        match claim.open(&dest) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                dest = file.with_file_name(format!("{stem}-{suffix}"));
                suffix += 1;
            }
            Err(error) => {
                return Err(format!(
                    "failed to back up {} to {}: {error}",
                    file.display(),
                    dest.display()
                ));
            }
        }
    }
    if let Err(error) = fs::copy(file, &dest) {
        // Remove the claimed name, so a failed copy leaves no empty backup behind.
        let _ = fs::remove_file(&dest);
        return Err(format!(
            "failed to back up {} to {}: {error}",
            file.display(),
            dest.display()
        ));
    }
    Ok(dest)
}

/// Whether `line` is a reason line a write made: `# why (YYYY-MM-DD): <text>`.
pub fn is_why(line: &str) -> bool {
    line.trim_start()
        .strip_prefix("# why (")
        .and_then(|rest| rest.split_once("): "))
        .is_some_and(|(date, _)| {
            date.len() == 10
                && date.bytes().enumerate().all(|(at, byte)| match at {
                    4 | 7 => byte == b'-',
                    _ => byte.is_ascii_digit(),
                })
        })
}

/// `above`, the blank and comment lines before a row and the row's indent, with the reason line
/// `why` as the last line before the row. An earlier reason in the comment block that touches the
/// row goes; every other line stays.
pub fn with_why(above: &str, why: &str) -> String {
    let (lines, indent) = without_reason(above);
    format!("{lines}{indent}{why}\n{indent}")
}

/// `above` with the reason line a write made taken out, as [`with_why`] finds it. Every other line
/// stays, so `above` comes back unchanged when it holds no reason line.
pub fn without_why(above: &str) -> String {
    let (lines, indent) = without_reason(above);
    format!("{lines}{indent}")
}

/// The lines of `above` before its row with the reason line taken out of the comment block that
/// touches the row, and the row's indent.
fn without_reason(above: &str) -> (String, &str) {
    let (lines, indent) = above.split_at(above.rfind('\n').map_or(0, |at| at + 1));
    let mut lines: Vec<&str> = lines.split_inclusive('\n').collect();
    let block = lines
        .iter()
        .rposition(|line| !line.trim_start().starts_with('#'))
        .map_or(0, |at| at + 1);
    if let Some(at) = lines[block..].iter().position(|line| is_why(line)) {
        lines.remove(block + at);
    }
    (lines.concat(), indent)
}

/// Appends `row` as one `[[models]]` table, under the reason line `why` when one is given. A parse
/// error leaves the file untouched.
pub fn append_catalog(path: &Path, row: &toml::Table, why: Option<&str>) -> Result<(), String> {
    append_rows(path, std::slice::from_ref(row), why)
}

/// Appends each of `rows` as a `[[models]]` table, in one durable write. A parse error leaves the file untouched.
pub fn append_catalog_rows(path: &Path, rows: &[toml::Table]) -> Result<(), String> {
    append_rows(path, rows, None)
}

fn append_rows(path: &Path, rows: &[toml::Table], why: Option<&str>) -> Result<(), String> {
    let _lock = crate::model_verbs::lock(path)?;
    let mut document = match fs::read_to_string(path) {
        Ok(text) => text
            .parse::<toml_edit::DocumentMut>()
            .map_err(|error| format!("cannot parse models file \"{}\": {error}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => toml_edit::DocumentMut::new(),
        Err(error) => {
            return Err(format!(
                "cannot read models file \"{}\": {error}",
                path.display()
            ));
        }
    };
    // The blank line toml_edit puts above a table that is not the first text of its file.
    let gap = if document.as_table().is_empty() { "" } else { "\n" };
    // An empty inline `models = []` holds no tables, so it becomes an array of tables here.
    let empty_inline = document
        .get("models")
        .and_then(toml_edit::Item::as_value)
        .and_then(toml_edit::Value::as_array)
        .is_some_and(toml_edit::Array::is_empty);
    if !document.contains_key("models") || empty_inline {
        document["models"] = toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new());
    }
    let array = document["models"]
        .as_array_of_tables_mut()
        .ok_or_else(|| format!("{}: models must be an array of tables", path.display()))?;
    for row in rows {
        let text =
            toml::to_string(row).map_err(|error| format!("encoding catalog row: {error}"))?;
        let parsed: toml_edit::DocumentMut = text
            .parse()
            .map_err(|error| format!("encoding catalog row: {error}"))?;
        let mut table = parsed.into_table();
        // A nested table left as a header becomes `[models.cost]`, and the next row's cost is a
        // duplicate key. An inline table stays inside this `[[models]]` item.
        inline_nested(&mut table);
        if let Some(why) = why {
            table.decor_mut().set_prefix(with_why(gap, why));
        }
        array.push(table);
    }
    frank_fs::durable_write::durable_write(path, document.to_string().as_bytes())
        .map_err(|error| format!("cannot write models file \"{}\": {error:#}", path.display()))
}

/// Removes every `[[models]]` table whose `fetchedFrom` is `provider`; returns how many were removed.
/// An empty inline `models = []` holds no tables, so it removes nothing and returns 0.
pub fn remove_fetched_catalog(path: &Path, provider: &str) -> Result<usize, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(format!(
                "cannot read models file \"{}\": {error}",
                path.display()
            ));
        }
    };
    let mut document = text
        .parse::<toml_edit::DocumentMut>()
        .map_err(|error| format!("cannot parse models file \"{}\": {error}", path.display()))?;
    let Some(item) = document.get_mut("models") else {
        return Ok(0);
    };
    if item
        .as_value()
        .and_then(toml_edit::Value::as_array)
        .is_some_and(toml_edit::Array::is_empty)
    {
        return Ok(0);
    }
    let array = item
        .as_array_of_tables_mut()
        .ok_or_else(|| format!("{}: models must be an array of tables", path.display()))?;
    let doomed: Vec<usize> = (0..array.len())
        .filter(|&index| {
            array
                .get(index)
                .and_then(|table| table.get("fetchedFrom"))
                .and_then(toml_edit::Item::as_str)
                == Some(provider)
        })
        .collect();
    if doomed.is_empty() {
        return Ok(0);
    }
    // Highest index first, so each remaining index still names the table it named when read.
    for &index in doomed.iter().rev() {
        array.remove(index);
    }
    frank_fs::durable_write::durable_write(path, document.to_string().as_bytes())
        .map_err(|error| format!("cannot write models file \"{}\": {error:#}", path.display()))?;
    Ok(doomed.len())
}

