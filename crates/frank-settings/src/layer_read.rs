//! The read of one settings layer, shared by a launch ([`crate::load`]) and the CLI preflight
//! ([`validate_global_only`]); [`Reading`] says which one is asking.

use super::*;

/// Who reads the layers. It decides whether a `!command` may run, so every reader states it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reading {
    /// A load: a global `!command` runs.
    Launch,
    /// The preflight: no `!command` runs, and each is assumed to print a value the load accepts.
    /// Only the global layer is read, so rules the project layer can satisfy are left to the load.
    Preflight,
}

/// Validates the agent directory's global settings file alone: the load's [`read`] of that layer with no
/// `!command` run, so the real load that follows still executes each one exactly once. On the safe
/// floor no file is read, so a safe run is never refused by its global file.
pub fn validate_global_only() -> Result<()> {
    if crate::safe::active() {
        return Ok(());
    }
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
    let path = frank_config::app::process_agent_dir(&app)?.join(FILE);
    read(&path, &path, false, Reading::Preflight).map(drop)
}

/// The `--version` share of [`validate_global_only`]: parses the global settings file and applies the moved and removed-key refusal, and nothing else. It builds no defaults, no registry and no `Settings`, so a flag-first shortcut stays cheap. A typed or shape error in a file that parses is left to the next command that loads settings. On the safe floor no file is read.
pub fn validate_version_fatal() -> Result<()> {
    if crate::safe::active() {
        return Ok(());
    }
    let agent_dir = frank_config::app::version_agent_dir(frank_theme::chat_theme::reject_moved_keys)?;
    let path = agent_dir.join(FILE);
    let Some((path, text)) = layer_text(&path)? else { return Ok(()) };
    let mut table = parse_table(&path, &text)?;
    check_moved_keys(&path, &mut table)
}

/// Reads one layer: format by extension, string resolution by layer, then the key checks. Every
/// failed `!command` is pushed to `warnings` as one line naming the file and the key. With
/// `lenient` set, an unknown key is dropped and one warning per key is pushed too; without, an
/// unknown key is the error it always was.
pub(super) fn read_layer(
    path: &Path,
    layer: Layer,
    reading: Reading,
    warnings: &mut Vec<String>,
    lenient: bool,
) -> Result<Option<(PathBuf, toml::Table)>> {
    match layer_text(path)? { Some((path, text)) => parse_layer(&path, &text, layer, reading, warnings, lenient).map(|t| Some((path, t))), None => Ok(None) }
}

/// Checks one layer's `text`, read from `path`: parses it, drops or refuses unknown keys, resolves
/// its strings, and runs the key checks.
pub(super) fn parse_layer(
    path: &Path,
    text: &str,
    layer: Layer,
    reading: Reading,
    warnings: &mut Vec<String>,
    lenient: bool,
) -> Result<toml::Table> {
    let mut table = parse_table(path, text)?;
    check_moved_keys(path, &mut table)?;
    let resolve_as = match reading {
        Reading::Launch => layer,
        // Commands are replaced while they are still raw text, so no literal that only looks like
        // the marker is mistaken for one. A project layer never runs a shell, so none can.
        Reading::Preflight => {
            drop_unresolved_commands(path, &mut table, "", &defaults()?)?;
            Layer::Project
        }
    };
    let timeout = shell_timeout(&table);
    let mut failures = Vec::new();
    resolve_table(&mut table, resolve_as, timeout, &mut failures);
    warnings.extend(
        failures
            .into_iter()
            .map(|failure| format!("warning: {}: {failure}", path.display())),
    );
    if lenient {
        warnings.extend(drop_unknown_keys(path, &mut table));
    }
    check_layer(path, &table)?;
    Ok(table)
}

/// The path segments of the unknown keys in `text` read from `path`, before any edit is checked.
pub(crate) fn unknown_keys_in(path: &Path, text: &str) -> Result<Vec<Vec<String>>> {
    let mut table = parse_table(path, text)?;
    Ok(unknown_keys(&mut table))
}

/// Parses `text` read from `path`, applies the moved-key refusal and checks the layer, without
/// resolving strings or running any `!command`. An unknown key is dropped from the checked copy
/// only: the file's text keeps it, and the load that reads the file names it as a warning.
pub(crate) fn check_text(path: &Path, text: &str) -> Result<toml::Table> {
    let mut table = parse_table(path, text)?;
    check_moved_keys(path, &mut table)?;
    drop_unknown_keys(path, &mut table);
    check_layer(path, &table)?;
    Ok(table)
}

/// What [`drop_unresolved_commands`] leaves in a kept `build.remote` `workDir` command, which
/// `build::check` skips: the value is unknown until the load runs it.
pub(super) const UNRESOLVED_COMMAND: &str = "\u{1}!command:";

/// A preflight's `!command`, read before any string resolves: its raw text starts with `!`.
/// An escaped `\!` and a literal `\u{1}!command:` do not, so they are never taken for a command.
fn is_unresolved_command(value: &toml::Value) -> bool {
    value.as_str().is_some_and(|text| text.starts_with('!'))
}

/// The registry default value of the key at `prefix`/`key`, for [`placeholder`]: `panel.cycle`
/// arrives as prefix `panel`, key `cycle`, and a top-level key as an empty prefix.
fn default_value(prefix: &str, key: &str) -> Option<toml::Value> {
    let id = if prefix.is_empty() {
        key.to_owned()
    } else {
        format!("{prefix}.{key}")
    };
    let meta = lookup(&id)?;
    // A text setting's default is the text itself (`ssh`, `""`), not TOML: parsing `""` as a
    // document would give an empty table, which then fails the string type.
    if matches!(meta.ty, SettingTy::Str | SettingTy::Path | SettingTy::Themes) {
        return Some(toml::Value::String(meta.default.to_owned()));
    }
    // Other registry defaults are bare TOML values (`["min", "dock"]`, `30`), which the document
    // parser rejects, so wrap the text as one assignment and take its value; a default that is
    // already a full document still parses as a document.
    let wrapped = format!("__frank_default = {}", meta.default);
    wrapped
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut table| table.remove("__frank_default"))
        .or_else(|| meta.default.parse().ok())
}

/// An unused element of the key's own default array for one unresolved `!command` element,
/// so distinctness checks still hold; with none unused `None` (reusing one duplicates).
fn placeholder(prefix: &str, key: &str, items: &[toml::Value], used: &[toml::Value]) -> Option<toml::Value> {
    default_value(prefix, key).and_then(|v| v.as_array().cloned()).into_iter().flatten()
        .find(|c| !items.iter().chain(used.iter()).any(|i| i == c))
}

/// [`drop_unresolved_commands`] for one array: command elements take [`placeholder`] or drop,
/// changed table elements drop whole, nested arrays recurse, the rest keeps its place.
fn drop_unresolved_in_array(path: &Path, items: &mut Vec<toml::Value>, prefix: &str, key: &str, defaults: &toml::Table) -> Result<()> {
    let original = items.clone();
    let mut kept = Vec::with_capacity(original.len());
    for item in &original {
        match item {
            toml::Value::Table(child) => {
                let mut child = child.clone();
                if !drop_unresolved_commands(path, &mut child, prefix, defaults)? { kept.push(toml::Value::Table(child)); }
            }
            toml::Value::Array(inner) => {
                let mut inner = inner.clone();
                drop_unresolved_in_array(path, &mut inner, prefix, key, defaults)?;
                kept.push(toml::Value::Array(inner));
            }
            _ if is_unresolved_command(item) => {
                // Finding 6: a `panel.cycle` that is too long or repeats a literal is refused here, before its command elements drop.
                if panel_cycle_refused(prefix, key, &original) { bail!("panel.cycle in {}: it has more entries than the four modes or repeats a mode; no `!command` output makes this valid", path.display()); }
                if let Some(s) = placeholder(prefix, key, &original, &kept) { kept.push(s); }
            }
            _ => kept.push(item.clone()),
        }
    }
    *items = kept;
    Ok(())
}

/// Whether `panel.cycle` cannot hold any more entries: longer than its four modes (`panel.rs`), or
/// with a literal repeated. Command elements are not counted as literals.
fn panel_cycle_refused(prefix: &str, key: &str, items: &[toml::Value]) -> bool {
    let id = if prefix.is_empty() { key.to_owned() } else { format!("{prefix}.{key}") };
    if id != "panel.cycle" { return false }
    let literals: Vec<&toml::Value> = items.iter().filter(|i| !is_unresolved_command(i)).collect();
    items.len() > 4 || literals.iter().enumerate().any(|(n, a)| literals[n + 1..].contains(a))
}

/// Preflight rule: an unresolved `!command` may be assumed to print some value a real load
/// accepts, but every literal-checkable real-load check (shape, ranges, `fx::check_refs`,
/// references to file-defined rows) must still run. Replaces unresolved validation commands:
/// a registry-defaulted scalar takes its default; an unrowed scalar is removed; an array
/// element takes [`placeholder`] or drops; a named row is completed from the defaults
/// ([`complete_named_row`]) where they hold no such row.
fn drop_unresolved_commands(path: &Path, table: &mut toml::Table, prefix: &str, defaults: &toml::Table) -> Result<bool> {
    let mut changed = false;
    let mut rows: Vec<(String, String, Vec<String>)> = Vec::new();
    // `retain` cannot carry an error out, so collect the first refusal and return it after.
    let mut refusal: Option<anyhow::Error> = None;
    table.retain(|key, value| match value {
        toml::Value::String(_) => {
            if !is_unresolved_command(value) { return true }
            changed = true;
            // A command-backed workDir has no value until the real load runs it: keep the marker, which build::check skips.
            if prefix == "build.remote" && key == "workDir" { *value = toml::Value::String(UNRESOLVED_COMMAND.to_owned()); return true }
            match default_value(prefix, key) { Some(f) => { *value = f; true } None => false }
        }
        toml::Value::Table(child) => {
            let dotted = if prefix.is_empty() { key.to_owned() } else { format!("{prefix}.{key}") };
            let commands: Vec<String> = child.iter().filter(|(_, v)| is_unresolved_command(v)).map(|(k, _)| k.clone()).collect();
            match drop_unresolved_commands(path, child, &dotted, defaults) { Ok(true) => { changed = true; rows.push((key.to_owned(), dotted, commands)) } Ok(false) => {} Err(e) => { refusal.get_or_insert(e); } };
            true
        }
        toml::Value::Array(items) => {
            if items.iter().any(has_unresolved_command) { changed = true }
            if let Err(e) = drop_unresolved_in_array(path, items, prefix, key, defaults) { refusal.get_or_insert(e); }
            true
        }
        _ => true,
    });
    if let Some(error) = refusal { return Err(error) }
    for (key, id, commands) in rows { complete_named_row(table, &key, &id, &commands, defaults) }
    Ok(changed)
}

/// Keeps a changed named row the defaults do not hold (finding 1) deserializable from a sibling row.
/// Only the fields that held a `!command` are filled from the sibling; a field the row never wrote
/// stays absent, so the shape check refuses it as the real load does.
fn complete_named_row(table: &mut toml::Table, key: &str, id: &str, commands: &[String], defaults: &toml::Table) {
    if matches!(dotted(defaults, id), Some(toml::Value::Table(_))) { return }
    let parent = id.rsplit_once('.').map(|(parent, _)| parent);
    let collection = match parent { Some(parent) => dotted(defaults, parent).and_then(toml::Value::as_table), None => dotted(defaults, key).and_then(toml::Value::as_table) };
    let template = collection.and_then(|c| c.values().find_map(toml::Value::as_table)).cloned();
    // No sibling row to complete from: each command field takes the built-in row's default for it, so the row's literal fields still run their checks. A command field with no such default drops the row whole, as before #521.
    let fills: Option<Vec<(String, toml::Value)>> = if template.is_none() {
        commands.iter().map(|field| parent.and_then(|p| builtin_row_default(p, field)).map(|value| (field.clone(), value))).collect()
    } else { None };
    let Some(toml::Value::Table(row)) = table.get_mut(key) else { table.remove(key); return };
    let Some(template) = template else {
        match fills {
            Some(fills) => for (field, value) in fills { row.insert(field, value); },
            None => { table.remove(key); }
        }
        return;
    };
    for field in commands { if let Some(value) = template.get(field) { row.entry(field.clone()).or_insert_with(|| value.clone()); } }
    for (field, value) in row.iter_mut() {
        if !is_unresolved_command(value) { continue }
        match template.get(field) { Some(fill) => *value = fill.clone(), None => if let toml::Value::String(t) = value { *t = template.values().find_map(toml::Value::as_str).unwrap_or("normal").to_owned() } }
    }
}

/// The registry default of `field` on a built-in row of the collection `parent` (`fxPresets.none.effect`
/// for `fxPresets`): the value a template-less row's command field takes.
fn builtin_row_default(parent: &str, field: &str) -> Option<toml::Value> {
    let prefix = format!("{parent}.");
    let meta = registry().iter().find(|meta| {
        meta.id.strip_prefix(&prefix).and_then(|rest| rest.rsplit_once('.')).is_some_and(|(_, key)| key == field)
    })?;
    // An enum default is bare text (`none`), which `default_value` cannot parse as TOML.
    if matches!(meta.ty, SettingTy::Enum(_)) { return Some(toml::Value::String(meta.default.to_owned())) }
    let (row_id, _) = meta.id.rsplit_once('.')?;
    default_value(row_id, field)
}

fn has_unresolved_command(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(_) => is_unresolved_command(value),
        toml::Value::Array(i) => i.iter().any(has_unresolved_command),
        toml::Value::Table(c) => c.values().any(has_unresolved_command),
        _ => false,
    }
}
