//! Write-back for settings layers: the `save_scope` family of writers, moved out of `lib.rs`.
//!
//! A writer resolves the layer the way a reader does ([`crate`]'s `layer_text` order: the exact
//! path, then `.yaml`, then `.yml`, first existing wins) and writes into that file, so a YAML-only
//! global layer never gains a shadow `settings.toml` that would outrank it on the next load. When
//! the exact path exists (with or without a YAML twin) or no file exists, the TOML behavior is the
//! original one verbatim: `toml_edit` keeps comments and decor, and a new file is TOML at the
//! caller's path. A YAML target is edited as text: only the lines of the touched key change, and the
//! result must parse to the wanted mapping and still hold every comment. A shape that cannot be
//! edited so is rewritten from its parsed mapping when the file has no `#`, and refused otherwise.
// Saves resolve the active layer twin so a YAML global survives single-key edits.
//
// Writers take no lock on the layer: each reads it and writes it in one pass, as on main. Every
// write that changes a key appends one row per key to the change log (`changes.rs`); a log that
// cannot be written never fails the settings write.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use frank_config::model_row::{is_why, with_why, without_why};
use frank_fs::durable_write::{DirFlush, durable_write, durable_write_deferred};

use crate::Edit;
use crate::changes::{append_locked, format_row, one_field};
use crate::logged_value::logged;
use crate::{check_layer, layer_text, parse_table};
use crate::unknown_keys::drop_unknown_keys;

/// One dotted-key edit: set `keys` to the value, or remove it when the value is `None`.
type KeyEdit = (Vec<String>, Option<toml::Value>);

/// How many seconds a writer waits for the change log's lock before it gives up. A holder that dies
/// frees its lock at once, so only a stuck holder makes a writer wait this long.
const LOCK_WAIT_SECS: u64 = 5;
pub(crate) const LOCK_WAIT: Duration = Duration::from_secs(LOCK_WAIT_SECS);

/// Opens the lock file at `path`, creating it and its folder when missing.
pub(crate) fn open_lock(path: &Path) -> Result<File> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        frank_fs::durable_write::create_private_dir(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

/// Writes the modified keys into the layer file at `path`, naming `who` in the change log. Only the
/// touched keys change: every other key, comment, blank line and table keeps its text and its place.
/// The result is validated as a settings layer before anything is written.
pub(crate) fn save_scope_by(path: &Path, edit: &Edit, who: &str) -> Result<()> {
    apply_edits(path, &key_edits(edit), edit.why.as_deref(), None, who)?.run()
}

/// [`save_scope_by`] that validates `panel.projectsFolders` against `resolved_roots`, the list the
/// load resolved from every layer, instead of the raw entries the winning file spells.
pub(crate) fn save_scope_with_project_roots(
    path: &Path,
    edit: &Edit,
    resolved_roots: &[String],
    who: &str,
) -> Result<()> {
    let roots = toml::Value::Array(
        resolved_roots
            .iter()
            .cloned()
            .map(toml::Value::String)
            .collect(),
    );
    apply_edits(
        path,
        &key_edits(edit),
        edit.why.as_deref(),
        Some(("panel.projectsFolders", &roots)),
        who,
    )?
    .run()
}

/// The text `save_scope` would leave in the file at `path` when it holds `current` (`None` for no
/// file). Reads and writes nothing: `path` picks TOML or YAML and names the file in errors. A YAML
/// text holds no reason line; the change log alone keeps the edit's reason.
pub(crate) fn edited_text(path: &Path, current: Option<&str>, edit: &Edit) -> Result<String> {
    match current {
        Some(text) if is_yaml(path) => yaml_text(path, text, &key_edits(edit), None),
        _ => toml_text(
            path,
            current.unwrap_or_default(),
            &key_edits(edit),
            edit.why.as_deref(),
            None,
        ),
    }
}

fn key_edits(edit: &Edit) -> Vec<KeyEdit> {
    edit.modified
        .iter()
        .map(|(keys, value)| (keys.clone(), Some(value.clone())))
        .collect()
}

/// [`save_scope_by`] of one key that leaves the directory flush to the caller.
pub(crate) fn save_key_deferred(
    path: &Path,
    keys: Vec<String>,
    value: toml::Value,
    who: &str,
) -> Result<DirFlush> {
    apply_edits(path, &[(keys, Some(value))], None, None, who)
}

/// Switches `provider` on or off in the global layer at `path`: on removes it from `disabledProviders` and,
/// where the list is in use, lists it in `enabledProviders`; off does the reverse. Returns whether either list
/// changed, so a provider already in that state writes nothing. A file with an `enabledProviders` key lists the
/// provider when it is switched on. A file without the key gets one only when `list_when_unset` is set, for a
/// provider that is off without a listing; the list then starts from the account-row providers, so the first switch
/// does not turn them off. `off` always writes the key. An explicit `[]` is never seeded.
pub(crate) fn set_provider_switch(
    path: &Path,
    provider: &str,
    on: bool,
    account_providers: &[String],
    list_when_unset: bool,
    who: &str,
) -> Result<bool> {
    let (enabled, disabled, explicit) = match resolved_yaml(path)? {
        Some((yaml_path, text)) => {
            let (enabled, disabled) = yaml_provider_lists(&yaml_path, &text, account_providers)?;
            (enabled, disabled, true)
        }
        None => {
            let doc = read_document(path)?;
            let explicit = doc.get("enabledProviders").is_some();
            let enabled = if explicit {
                provider_list(&doc, "enabledProviders")
            } else {
                account_providers.to_vec()
            };
            (enabled, provider_list(&doc, "disabledProviders"), explicit)
        }
    };
    let listed = explicit || list_when_unset;
    let Some((enabled, disabled)) = switch_lists(enabled, disabled, provider, on, listed) else {
        return Ok(false);
    };
    let mut edit = Edit::new();
    if listed || !on {
        edit.set(
            "enabledProviders",
            toml::Value::Array(enabled.into_iter().map(toml::Value::String).collect()),
        );
    }
    edit.set(
        "disabledProviders",
        toml::Value::Array(disabled.into_iter().map(toml::Value::String).collect()),
    );
    apply_edits(path, &key_edits(&edit), None, None, who)?.run()?;
    Ok(true)
}

/// The lists after switching `provider`, or `None` when neither list changed. `listed` says `on` adds the provider
/// to `enabled`.
fn switch_lists(
    mut enabled: Vec<String>,
    mut disabled: Vec<String>,
    provider: &str,
    on: bool,
    listed: bool,
) -> Option<(Vec<String>, Vec<String>)> {
    let before = (enabled.clone(), disabled.clone());
    if on {
        if listed && !enabled.iter().any(|id| id == provider) {
            enabled.push(provider.to_owned());
        }
        disabled.retain(|id| id != provider);
    } else {
        enabled.retain(|id| id != provider);
        if !disabled.iter().any(|id| id == provider) {
            disabled.push(provider.to_owned());
        }
    }
    (before != (enabled.clone(), disabled.clone())).then_some((enabled, disabled))
}

/// The file a row write to table `id` row `row` goes to: the file that owns the table when `path`
/// is an agent directory's `settings.toml` beside a `settings.d` directory, else `path` itself.
fn target_file(path: &Path, id: &str, row: &str) -> Result<PathBuf, String> {
    let agent_file = path.file_name().and_then(|name| name.to_str()) == Some("settings.toml");
    let project_file = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some(".frank");
    if agent_file
        && !project_file
        && let Some(parent) = path.parent()
        && parent.join("settings.d").is_dir()
    {
        return crate::settings_d::row_file(path, id, Some(row));
    }
    Ok(path.to_path_buf())
}

/// Replaces one row of a table-valued setting in the layer file at `path`, or removes the row when
/// `value` is `None`, naming `who` in the change log. Comments and order are kept as in
/// `save_scope_by`, and the result is validated the same way, so a bad row writes nothing.
pub(crate) fn save_table_row_by(
    path: &Path,
    id: &str,
    row: &str,
    value: Option<&str>,
    who: &str,
) -> Result<()> {
    let target = target_file(path, id, row).map_err(anyhow::Error::msg)?;
    let value = value.map(|value| toml::Value::String(value.to_owned()));
    apply_edits(&target, &[(vec![id.to_owned(), row.to_owned()], value)], None, None, who)?.run()
}

/// [`save_table_row_by`] for several rows as one change, each row `(file, id, row, value)`. The rows
/// of one file are one write, and the files are written in the order of their paths. A write that
/// fails after an earlier file was written says which files hold their rows.
pub(crate) fn save_table_rows(rows: &[(&Path, &str, &str, Option<&str>)], who: &str) -> Result<()> {
    let mut layers: BTreeMap<PathBuf, Vec<KeyEdit>> = BTreeMap::new();
    for &(path, id, row, value) in rows {
        let target = target_file(path, id, row).map_err(anyhow::Error::msg)?;
        let value = value.map(|value| toml::Value::String(value.to_owned()));
        layers
            .entry(target)
            .or_default()
            .push((vec![id.to_owned(), row.to_owned()], value));
    }
    let mut written: Vec<String> = Vec::new();
    for (path, edits) in &layers {
        let applied = apply_edits(path, edits, None, None, who).and_then(DirFlush::run);
        if written.is_empty() {
            applied?;
        } else {
            applied
                .with_context(|| format!("{} was written, the rest was not", written.join(", ")))?;
        }
        written.push(path.display().to_string());
    }
    Ok(())
}

/// Replaces the sub-table `row` of the table-valued setting `id` in the layer file at `path`, or
/// removes it when `entry` is `None`, naming `who` in the change log. The entry is written as its
/// own `[id.row]` table, and the rest of the file keeps its text, as in `save_table_row_by`.
pub(crate) fn save_table_entry_by(
    path: &Path,
    id: &str,
    row: &str,
    entry: Option<toml::Table>,
    who: &str,
) -> Result<()> {
    let target = target_file(path, id, row).map_err(anyhow::Error::msg)?;
    let entry = entry.map(toml::Value::Table);
    apply_edits(&target, &[(vec![id.to_owned(), row.to_owned()], entry)], None, None, who)?.run()
}

/// Removes the dotted key `id` from the TOML layer `path` resolves to, and logs its old value with
/// `who` as the maker. The lines of the key's value are cut from the text, so the comments above it
/// stay, except the `# why` line, which would read as the next row's reason. A YAML layer and a file
/// that does not hold the key are refused and not touched.
pub(crate) fn remove_value_by(path: &Path, id: &str, who: &str) -> Result<()> {
    let Some((file, text)) = layer_text(path)? else {
        bail!(
            "{} does not exist, so it does not set `{id}`",
            path.display()
        );
    };
    if is_yaml(&file) {
        bail!(
            "`{id}` is set in {}: remove it there by hand",
            file.display()
        );
    }
    let parsed = toml_edit::ImDocument::parse(text.as_str())
        .with_context(|| format!("parsing {}", file.display()))?;
    let (parents, last) = match id.rsplit_once('.') {
        Some((parents, last)) => (Some(parents), last),
        None => (None, id),
    };
    // toml_edit holds the comments above a key as part of that key, so removing it from the
    // document would delete them. A value on lines of its own is cut out of the text instead.
    let mut own = Some(parsed.as_table());
    for part in parents.into_iter().flat_map(|parents| parents.split('.')) {
        own = own
            .and_then(|table| table.get(part))
            .and_then(toml_edit::Item::as_table);
    }
    let span = own
        .and_then(|table| table.get_key_value(last))
        .filter(|(_, item)| item.is_value())
        .and_then(|(key, item)| Some((key.span()?.start, item.span()?.end)));
    let next = match span {
        Some((start, end)) => {
            let line = text[..start].rfind('\n').map_or(0, |at| at + 1);
            let start = match text[..line].split_inclusive('\n').next_back() {
                Some(above) if is_why(above) => line - above.len(),
                _ => line,
            };
            let end = text[end..].find('\n').map_or(text.len(), |at| end + at + 1);
            [&text[..start], &text[end..]].concat()
        }
        // A key in an inline table, or one that holds a table, has no line of its own to cut.
        None => {
            let mut doc = parsed.into_mut();
            let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
            for part in parents.into_iter().flat_map(|parents| parents.split('.')) {
                let Some(next) = table
                    .get_mut(part)
                    .and_then(|item| item.as_table_like_mut())
                else {
                    bail!("{} does not set `{id}`", file.display());
                };
                table = next;
            }
            if table.remove(last).is_none() {
                bail!("{} does not set `{id}`", file.display());
            }
            doc.to_string()
        }
    };
    let mut written = parse_table(&file, &next)?;
    drop_unknown_keys(&file, &mut written);
    check_layer(&file, &written)?;
    durable_write(&file, next.as_bytes())?;
    let keys = id.split('.').map(str::to_owned).collect();
    record(&file, Some(&text), &[(keys, None)], None, who);
    Ok(())
}

/// Applies `edits` to the layer `path` resolves to, its `.yaml`/`.yml` twin when only that exists,
/// otherwise the exact path with the TOML behavior, and logs what changed and `why`. The caller
/// flushes the directory with the returned [`DirFlush`]. Every setting write passes through here.
fn apply_edits(
    path: &Path,
    edits: &[KeyEdit],
    why: Option<&str>,
    validation: Option<(&str, &toml::Value)>,
    who: &str,
) -> Result<DirFlush> {
    let before = layer_text(path)?;
    let (written, flush) = match &before {
        Some((resolved, text)) if is_yaml(resolved) => {
            let flush = write_text(resolved, &yaml_text(resolved, text, edits, validation)?)?;
            (resolved.as_path(), flush)
        }
        _ => {
            let flush = write_text(
                path,
                &toml_text(path, &read_text(path)?, edits, why, validation)?,
            )?;
            (path, flush)
        }
    };
    record(written, before.as_ref().map(|(_, text)| text.as_str()), edits, why, who);
    Ok(flush)
}

/// Logs a write already made to `path`. A log that cannot be written never fails the settings
/// write.
fn record(path: &Path, old_text: Option<&str>, edits: &[KeyEdit], why: Option<&str>, who: &str) {
    let result = frank_config::app::load(|_| Ok(()))
        .and_then(|app| frank_config::app::process_agent_dir(&app))
        .and_then(|dir| log_changes(&dir, path, old_text, edits, why, who));
    if let Err(error) = result {
        eprintln!("warning: settings change not logged: {error:#}");
    }
}

/// Who is writing, as the change log names it. A lane names itself, an agent names its session or
/// its chat's transcript from the environment it carries, and with none of these the write is a
/// person's, `user`.
pub(crate) fn maker() -> String {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let transcript = env("LAND_TRANSCRIPT").and_then(|transcript| {
        Path::new(&transcript)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    });
    if env("FRANK_LANE_DAEMON_SOCKET").is_some() || env("FRANK_LANE_DEPTH").is_some() {
        if let Some(lane) = env("FRANK_LANE_OWNER").or_else(|| env("FRANK_LANE_ID")) {
            return format!("agent lane:{lane}");
        }
        return match transcript {
            Some(stem) => format!("agent session:{stem}"),
            None => "agent".to_owned(),
        };
    }
    match transcript {
        Some(stem) => format!("agent chat:{stem}"),
        None => "user".to_owned(),
    }
}

/// Whether `path` is a throwaway copy rather than a settings file: under the temp directory and not
/// part of the agent directory. The `frank role` dry run makes each edit on such a copy, and that
/// run changes no setting.
fn is_scratch(path: &Path, agent_dir: &Path, temp: &Path) -> bool {
    path.starts_with(temp) && (!path.starts_with(agent_dir) || temp.starts_with(agent_dir))
}

/// Appends one row for each edited key whose value differs from the one in `old_text`, the text of
/// `path` before the write. The rows go in one append under the change log's sidecar lock.
fn log_changes(
    agent_dir: &Path,
    path: &Path,
    old_text: Option<&str>,
    edits: &[KeyEdit],
    why: Option<&str>,
    who: &str,
) -> Result<()> {
    if is_scratch(path, agent_dir, &std::env::temp_dir()) {
        return Ok(());
    }
    let old = match old_text {
        Some(text) => parse_table(path, text)?,
        None => toml::Table::new(),
    };
    let span = frank_types::since_epoch(SystemTime::now()).unwrap_or_default();
    let time = frank_types::now_iso8601();
    let file = one_field(&path.to_string_lossy());
    let who = one_field(who);
    let why = one_field(why.unwrap_or_default());
    let changed: Vec<(&[String], Option<&toml::Value>, Option<&toml::Value>)> = edits
        .iter()
        .filter_map(|(keys, new)| {
            let old = lookup(&old, keys);
            (old != new.as_ref()).then_some((keys.as_slice(), old, new.as_ref()))
        })
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    let backup = old_text
        .and_then(|text| backup_of(path, text, span.as_secs()))
        .map_or_else(String::new, |backup| one_field(&backup.to_string_lossy()));
    let mut rows = String::new();
    for (index, (keys, old, new)) in changed.into_iter().enumerate() {
        let text = |value: Option<&toml::Value>| {
            value.map_or_else(String::new, |value| logged(keys, value))
        };
        let old_logged = text(old);
        let new_logged = text(new);
        let id = format!("{:x}", span.as_nanos() + index as u128);
        let key = one_field(&keys.join("."));
        // metric, evidence and history have nothing to record and stay empty.
        let fields: [&str; 14] = [
            time.as_str(),
            id.as_str(),
            "setting",
            key.as_str(),
            old_logged.as_str(),
            new_logged.as_str(),
            file.as_str(),
            backup.as_str(),
            file.as_str(),
            why.as_str(),
            "",
            "",
            "",
            who.as_str(),
        ];
        rows.push_str(&format_row(&fields));
    }
    append_locked(agent_dir, &rows)
}

/// The value at the dotted `keys` in `table`.
fn lookup<'a>(table: &'a toml::Table, keys: &[String]) -> Option<&'a toml::Value> {
    let (last, parents) = keys.split_last()?;
    let mut table = table;
    for part in parents {
        table = table.get(part)?.as_table()?;
    }
    table.get(last)
}

/// The `<name>.bak-<unix seconds>[-n]` copy a caller took of `path` before this write: the newest
/// one of the last minute that holds `old_text`. `None` when the caller took none.
fn backup_of(path: &Path, old_text: &str, now: u64) -> Option<PathBuf> {
    let prefix = format!("{}.bak-", path.file_name()?.to_str()?);
    std::fs::read_dir(path.parent()?)
        .ok()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            let stamp = name.strip_prefix(&prefix)?;
            let (secs, suffix) = stamp.split_once('-').unwrap_or((stamp, "0"));
            let secs: u64 = secs.parse().ok()?;
            let suffix: u32 = suffix.parse().ok()?;
            (now.saturating_sub(secs) <= 60).then(|| (secs, suffix, entry.path()))
        })
        .filter(|(_, _, copy)| std::fs::read_to_string(copy).is_ok_and(|text| text == old_text))
        .max()
        .map(|(_, _, copy)| copy)
}

/// The resolved layer file and its text when it is YAML, or `None` when TOML (or nothing) wins.
fn resolved_yaml(path: &Path) -> Result<Option<(PathBuf, String)>> {
    Ok(match layer_text(path)? {
        Some((resolved, text)) if is_yaml(&resolved) => Some((resolved, text)),
        _ => None,
    })
}

pub(crate) fn is_yaml(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("yaml") || extension.eq_ignore_ascii_case("yml")
        })
}

/// Applies the edits to a YAML layer's text: parse the mapping, set or remove each dotted key, make
/// the same change in the text, and validate the merged result as a settings layer. Every refusal
/// bails before the file is touched.
fn yaml_text(
    path: &Path,
    text: &str,
    edits: &[KeyEdit],
    validation: Option<(&str, &toml::Value)>,
) -> Result<String> {
    let mut root = yaml_root(text).with_context(|| format!("parsing {}", path.display()))?;
    if !root.is_mapping() {
        bail!(
            "{}: settings YAML root is not a mapping; refusing to rewrite it",
            path.display()
        );
    }
    check_yaml_string_keys(&root, path)?;
    let mut edited = Some(text.to_owned());
    for (keys, value) in edits {
        let before = root.clone();
        let Some(mapping) = root.as_mapping_mut() else {
            bail!(
                "{}: settings YAML root is not a mapping; refusing to rewrite it",
                path.display()
            );
        };
        set_in_yaml(mapping, keys, value.as_ref(), path)?;
        if root != before {
            let new = value.as_ref().map(|value| toml_to_yaml(value, path)).transpose()?;
            edited = edited.and_then(|text| edit_yaml_text(&text, keys, new.as_ref()));
        }
    }
    let edited = edited.filter(|edited| {
        yaml_root(edited).is_ok_and(|parsed| parsed == root) && keeps_comments(text, edited)
    });
    let text = match edited {
        Some(edited) => edited,
        None if !text.contains('#') => reserialize(&root, path)?,
        None => {
            let keys: Vec<String> = edits.iter().map(|(keys, _)| keys.join(".")).collect();
            bail!(
                "{}: cannot change `{}` without losing a comment (a flow mapping, an anchor or alias, or a comment inside the replaced value); nothing was written, edit the file by hand",
                path.display(),
                keys.join("`, `")
            );
        }
    };
    check_written(path, &text, validation)?;
    Ok(text)
}

/// The parsed YAML `text`. A text with no value (empty, or only comments) is an empty mapping.
fn yaml_root(text: &str) -> serde_yaml::Result<serde_yaml::Value> {
    Ok(match serde_yaml::from_str(text)? {
        serde_yaml::Value::Null => serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        root => root,
    })
}

/// The whole mapping as new YAML text, for a file with no comment to lose.
fn reserialize(root: &serde_yaml::Value, path: &Path) -> Result<String> {
    let text =
        serde_yaml::to_string(root).with_context(|| format!("encoding {}", path.display()))?;
    let reparsed: serde_yaml::Value =
        serde_yaml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if reparsed != *root {
        bail!(
            "{}: settings YAML would not survive a rewrite unchanged; refusing to write it",
            path.display()
        );
    }
    Ok(text)
}

/// The byte offset of the `#` that starts the comment on `line`, if it has one. A `#` inside a
/// quoted scalar is text. So is one with no space before it, unless it directly follows a closing
/// quote or a flow indicator. This reads one line alone, so [`comments`] is the check that no
/// comment was lost.
fn comment_start(line: &str) -> Option<usize> {
    let mut chars = line.char_indices().peekable();
    let mut quote = None;
    let mut token_start = true;
    let mut depth = 0_usize;
    let mut previous = ' ';
    while let Some((at, c)) = chars.next() {
        // Whether a comment may follow `c` with no space.
        let mut separates = false;
        if let Some(open) = quote {
            if open == '"' && c == '\\' {
                chars.next();
            } else if c == open {
                if open == '\'' && chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    chars.next();
                } else {
                    quote = None;
                    separates = true;
                }
            }
        } else {
            match c {
                '#' if previous.is_whitespace() => return Some(at),
                '"' | '\'' if token_start => {
                    quote = Some(c);
                    token_start = false;
                }
                // An anchor or a tag: the value, quoted or not, still follows.
                '&' | '!' if token_start => {
                    while chars
                        .next_if(|&(_, next)| {
                            !next.is_whitespace() && !(depth > 0 && ",[]{}".contains(next))
                        })
                        .is_some()
                    {}
                }
                '[' | '{' if token_start => {
                    depth += 1;
                    separates = true;
                }
                ']' | '}' if depth > 0 => {
                    depth -= 1;
                    token_start = false;
                    separates = true;
                }
                ',' if depth > 0 => {
                    token_start = true;
                    separates = true;
                }
                ':' if chars.peek().is_none_or(|&(_, next)| next.is_whitespace()) => {
                    token_start = true;
                }
                '-' if token_start && chars.peek().is_none_or(|&(_, next)| next.is_whitespace()) => {}
                ' ' | '\t' => {}
                _ => token_start = false,
            }
        }
        previous = if separates { ' ' } else { c };
    }
    None
}

/// Every comment of `text`, as the parser reads it: a `#` starts one when other text after it, to
/// the end of its line, parses to the same value. This also finds a comment after a value that ends
/// on a continuation line, which a scan of one line cannot.
fn comments(text: &str) -> Vec<&str> {
    let Ok(root) = yaml_root(text) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut probe = String::with_capacity(text.len() + 2);
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        let comment = content.match_indices('#').find(|&(at, _)| {
            probe.clear();
            probe.push_str(&text[..start + at]);
            probe.push_str(if &content[at..] == "#x" { "#y" } else { "#x" });
            probe.push_str(&text[start + content.len()..]);
            yaml_root(&probe).is_ok_and(|parsed| parsed == root)
        });
        if let Some((at, _)) = comment {
            found.push(content[at..].trim_end());
        }
        start += line.len();
    }
    found
}

/// Whether every comment of `old`, counted, is still in `new`.
fn keeps_comments(old: &str, new: &str) -> bool {
    let mut left = std::collections::HashMap::<&str, usize>::new();
    for comment in comments(new) {
        *left.entry(comment).or_default() += 1;
    }
    comments(old).into_iter().all(|comment| match left.get_mut(comment) {
        Some(count) if *count > 0 => {
            *count -= 1;
            true
        }
        _ => false,
    })
}

/// A line that holds no YAML content: blank, a comment, or a document marker.
fn is_filler(line: &str) -> bool {
    let trimmed = line.trim();
    let marker = &line[..comment_start(line).unwrap_or(line.len())];
    trimmed.is_empty() || trimmed.starts_with('#') || marker.trim_end() == "---"
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// `end` moved back over the blank and comment lines that close `lines[start..end]`.
fn trim_filler(lines: &[String], start: usize, mut end: usize) -> usize {
    while end > start && is_filler(&lines[end - 1]) {
        end -= 1;
    }
    end
}

/// The key of a `key: value` line without its indent, and the offset just past the colon.
fn split_key(line: &str) -> Option<(String, usize)> {
    let token_end = match line.chars().next()? {
        quote @ ('"' | '\'') => {
            let mut chars = line.char_indices().skip(1).peekable();
            loop {
                let (at, c) = chars.next()?;
                if quote == '"' && c == '\\' {
                    chars.next();
                } else if c == quote {
                    if quote == '\'' && chars.peek().is_some_and(|&(_, next)| next == '\'') {
                        chars.next();
                    } else {
                        break at + 1;
                    }
                }
            }
        }
        '{' | '[' | '?' => return None,
        _ => line.char_indices().find_map(|(at, c)| {
            (c == ':' && line[at + 1..].chars().next().is_none_or(char::is_whitespace))
                .then_some(at)
        })?,
    };
    let spaces = line[token_end..].len() - line[token_end..].trim_start().len();
    let colon = token_end + spaces;
    if !line[colon..].starts_with(':') {
        return None;
    }
    let key = serde_yaml::from_str::<String>(line[..token_end].trim_end()).ok()?;
    Some((key, colon + 1))
}

/// One `key:` entry of a block mapping: its lines are `lines[line..end]`.
struct Entry {
    line: usize,
    end: usize,
    after_colon: usize,
    /// Whether only a comment, or nothing, follows the colon.
    bare: bool,
}

fn find_entry(
    lines: &[String],
    start: usize,
    end: usize,
    indent: usize,
    key: &str,
) -> Option<Entry> {
    let (line, after_colon) = (start..end).find_map(|at| {
        let content = lines[at].trim_end_matches(['\r', '\n']);
        if is_filler(content) || indent_of(content) != indent {
            return None;
        }
        let (name, after) = split_key(&content[indent..])?;
        (name == key).then_some((at, indent + after))
    })?;
    let content = lines[line].trim_end_matches(['\r', '\n']);
    let value_end = comment_start(content).unwrap_or(content.len());
    let bare = content[after_colon..value_end.max(after_colon)].trim().is_empty();
    let mut next = line + 1;
    while next < end {
        let text = lines[next].trim_end();
        // A block list may sit at its key's own indent.
        let item = bare && indent_of(text) == indent && is_item(&text[indent_of(text)..]);
        if !is_filler(text) && indent_of(text) <= indent && !item {
            break;
        }
        next += 1;
    }
    Some(Entry {
        line,
        end: trim_filler(lines, line + 1, next),
        after_colon,
        bare,
    })
}

/// The index of the line that sets the dotted `keys` in the YAML `text`, or of the flow mapping that
/// holds it.
pub(crate) fn yaml_line(text: &str, keys: &[&str]) -> Option<usize> {
    let lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let (mut start, mut end) = (0, lines.len());
    let mut found = None;
    for key in keys {
        let indent = lines[start..end].iter().find(|line| !is_filler(line)).map(|line| indent_of(line));
        let Some(entry) = indent.and_then(|indent| find_entry(&lines, start, end, indent, key)) else {
            break;
        };
        found = Some(entry.line);
        (start, end) = (entry.line + 1, entry.end);
    }
    found
}

fn is_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

/// `value` on one line, in the quoting of the text `old` it replaces.
fn inline_yaml(old: &str, value: &serde_yaml::Value) -> Option<String> {
    let Some(text) = value.as_str() else {
        return match value {
            serde_yaml::Value::Sequence(_) | serde_yaml::Value::Mapping(_) => {
                serde_json::to_string(value).ok()
            }
            _ => Some(serde_yaml::to_string(value).ok()?.trim_end().to_owned()),
        };
    };
    if old.starts_with('"') {
        return serde_json::to_string(text).ok();
    }
    if old.starts_with('\'') && !text.chars().any(char::is_control) {
        return Some(format!("'{}'", text.replace('\'', "''")));
    }
    let plain = serde_yaml::to_string(value).ok()?;
    let plain = plain.trim_end();
    if plain.contains('\n') {
        return serde_json::to_string(text).ok();
    }
    Some(plain.to_owned())
}

/// `value` as a flow list in the style of the flow list `old`.
fn flow_list(old: &str, items: &[serde_yaml::Value]) -> Option<String> {
    let quote = old[1..].trim_start().chars().next().filter(|&c| c == '"' || c == '\'');
    let items = items
        .iter()
        .map(|item| {
            let text = inline_yaml(quote.map_or("", |c| if c == '"' { "\"" } else { "'" }), item)?;
            let unsafe_plain = item.is_string()
                && !text.starts_with(['"', '\''])
                && text.contains([',', '[', ']', '{', '}']);
            if unsafe_plain {
                serde_json::to_string(item).ok()
            } else {
                Some(text)
            }
        })
        .collect::<Option<Vec<_>>>()?;
    Some(format!("[{}]", items.join(", ")))
}

/// `value` as block YAML lines, each indented by `indent` spaces.
fn block_lines(value: &serde_yaml::Value, indent: usize, eol: &str) -> Option<Vec<String>> {
    let text = serde_yaml::to_string(value).ok()?;
    Some(
        text.lines()
            .map(|line| format!("{:indent$}{line}{eol}", ""))
            .collect(),
    )
}

/// The lines of a block list changed to `items`: a kept item keeps its line and the comment lines
/// above it. `None` when `old` is not a list of one-line items.
fn merge_items(old: &[String], items: &[serde_yaml::Value], eol: &str) -> Option<Vec<String>> {
    let indent = indent_of(old.iter().find(|line| !is_filler(line))?);
    let mut kept: Vec<(serde_yaml::Value, &[String])> = Vec::new();
    let mut from = 0;
    let mut style = "";
    for (at, line) in old.iter().enumerate() {
        if is_filler(line) {
            continue;
        }
        let content = line.trim_end();
        if indent_of(content) != indent || !content[indent..].starts_with("- ") {
            return None;
        }
        let value_end = comment_start(content).unwrap_or(content.len());
        let scalar = content[indent + 2..value_end].trim();
        if kept.is_empty() {
            style = scalar;
        }
        kept.push((serde_yaml::from_str(scalar).ok()?, &old[from..=at]));
        from = at + 1;
    }
    let mut lines: Vec<String> = Vec::new();
    for item in items {
        // The last line of the file may have no line ending, and may move up.
        if let Some(line) = lines.last_mut() {
            end_line(line, eol);
        }
        match kept.iter().position(|(value, _)| value == item) {
            Some(at) => lines.extend_from_slice(kept.remove(at).1),
            None => lines.push(format!("{:indent$}- {}{eol}", "", inline_yaml(style, item)?)),
        }
    }
    Some(lines)
}

/// Ends `line` with `eol` when it has no line ending, so a line can follow it.
fn end_line(line: &mut String, eol: &str) {
    if !line.ends_with('\n') {
        line.push_str(eol);
    }
}

/// Sets the key at `keys` to `value` in the YAML `text`, or removes it when `value` is `None`,
/// touching only that key's lines. `None` when the shape on the way is not a block mapping. The
/// caller checks that the result parses to the wanted mapping and keeps every comment.
fn edit_yaml_text(
    text: &str,
    keys: &[String],
    value: Option<&serde_yaml::Value>,
) -> Option<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text.split_inclusive('\n').map(str::to_owned).collect();
    let mut start = 0;
    let mut end = lines.len();
    let mut indent = lines.iter().find(|line| !is_filler(line)).map_or(0, |line| indent_of(line));
    let mut parent: Option<Entry> = None;
    for (depth, key) in keys.iter().enumerate() {
        let last = depth + 1 == keys.len();
        let Some(entry) = find_entry(&lines, start, end, indent, key) else {
            let mut nested = value?.clone();
            for key in keys[depth..].iter().rev() {
                let mut mapping = serde_yaml::Mapping::new();
                mapping.insert(serde_yaml::Value::String(key.clone()), nested);
                nested = serde_yaml::Value::Mapping(mapping);
            }
            // In a file with no key yet, the new one follows the comments.
            let at = match trim_filler(&lines, start, end) {
                0 => end,
                at => at,
            };
            if at > 0 {
                end_line(&mut lines[at - 1], eol);
            }
            lines.splice(at..at, block_lines(&nested, indent, eol)?);
            return Some(lines.concat());
        };
        if !last {
            start = entry.line + 1;
            end = entry.end;
            if !entry.bare {
                // An empty `{}`, as removing the last row leaves it, becomes a block mapping.
                let line = &mut lines[entry.line];
                let rest = &line[entry.after_colon..];
                let brace = entry.after_colon + rest.len() - rest.trim_start().len();
                if !line[brace..].starts_with("{}") {
                    return None;
                }
                line.replace_range(entry.after_colon..brace + 2, "");
                end = start;
                indent += 2;
                parent = Some(entry);
                continue;
            }
            let child = lines[start..end].iter().find(|line| !is_filler(line))?;
            if indent_of(child) <= indent {
                return None;
            }
            indent = indent_of(child);
            parent = Some(entry);
            continue;
        }
        let Some(value) = value else {
            // The comments of the removed lines stay, each on a line of its own.
            let comments: Vec<String> = lines[entry.line..entry.end]
                .iter()
                .filter_map(|line| {
                    let comment = line[comment_start(line)?..].trim_end();
                    Some(format!("{:indent$}{comment}{eol}", ""))
                })
                .collect();
            let left = end - (entry.end - entry.line) + comments.len();
            lines.splice(entry.line..entry.end, comments);
            if let Some(parent) = parent
                && lines[start..left].iter().all(|line| is_filler(line))
            {
                lines[parent.line].insert_str(parent.after_colon, " {}");
            }
            return Some(lines.concat());
        };
        let line = lines[entry.line].clone();
        let content = line.trim_end_matches(['\r', '\n']);
        let ending = &line[content.len()..];
        let value_end = comment_start(content).unwrap_or(content.len()).max(entry.after_colon);
        let written = &content[entry.after_colon..value_end];
        let old = written.trim();
        let space = if old.is_empty() {
            " "
        } else {
            &written[..written.len() - written.trim_start().len()]
        };
        // The comment with the spaces before it, one added when it touched the old value.
        let mut tail = String::new();
        if value_end < content.len() {
            let comment = &content[content[..value_end].trim_end().len()..];
            if comment.starts_with('#') {
                tail.push(' ');
            }
            tail.push_str(comment);
        }
        let head = &content[..entry.after_colon];
        let one_line = entry.end == entry.line + 1;
        let replacement = match value {
            serde_yaml::Value::Sequence(items) if !items.is_empty() => {
                if one_line && old.starts_with('[') {
                    vec![format!("{head}{space}{}{tail}{ending}", flow_list(old, items)?)]
                } else {
                    let merged = (entry.bare && !one_line)
                        .then(|| merge_items(&lines[entry.line + 1..entry.end], items, eol))
                        .flatten();
                    let body = match merged {
                        Some(body) => body,
                        None => block_lines(value, indent, eol)?,
                    };
                    let mut block = vec![format!("{head}{tail}{eol}")];
                    block.extend(body);
                    block
                }
            }
            serde_yaml::Value::Mapping(mapping) if !mapping.is_empty() => {
                let mut block = vec![format!("{head}{tail}{eol}")];
                block.extend(block_lines(value, indent + 2, eol)?);
                block
            }
            _ => vec![format!("{head}{space}{}{tail}{ending}", inline_yaml(old, value)?)],
        };
        lines.splice(entry.line..entry.end, replacement);
        return Some(lines.concat());
    }
    None
}

/// Refuses a non-string mapping key anywhere in the YAML root: TOML keys are strings, so such a
/// file could not be validated or rewritten without loss.
fn check_yaml_string_keys(value: &serde_yaml::Value, path: &Path) -> Result<()> {
    match value {
        serde_yaml::Value::Mapping(mapping) => {
            for (key, child) in mapping {
                if !key.is_string() {
                    bail!(
                        "{}: settings YAML key {key:?} is not a string; refusing to rewrite it",
                        path.display()
                    );
                }
                check_yaml_string_keys(child, path)?;
            }
        }
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                check_yaml_string_keys(item, path)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Sets the key at `keys` in a YAML mapping to `value`, or removes it when `value` is `None`,
/// creating missing parent mappings and preserving every other key.
fn set_in_yaml(
    mapping: &mut serde_yaml::Mapping,
    keys: &[String],
    value: Option<&toml::Value>,
    path: &Path,
) -> Result<()> {
    let Some((last, parents)) = keys.split_last() else {
        bail!("empty settings key");
    };
    let mut table = mapping;
    for part in parents {
        let part_key = serde_yaml::Value::String(part.clone());
        // Removing a row of a table that is not there creates nothing.
        if value.is_none() && !table.contains_key(&part_key) {
            return Ok(());
        }
        let entry = table
            .entry(part_key)
            .or_insert_with(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
        let Some(next) = entry.as_mapping_mut() else {
            bail!("`{part}` in {} is not a table", path.display());
        };
        table = next;
    }
    let key = serde_yaml::Value::String(last.clone());
    match value {
        None => {
            table.remove(&key);
        }
        Some(value) => {
            table.insert(key, toml_to_yaml(value, path)?);
        }
    }
    Ok(())
}

/// The YAML value `value` converts to without loss. Settings values are bool, integer, float,
/// string, array and table; a datetime becomes a string only by changing its type, so it bails,
/// as does an infinite float YAML numbers cannot name (the merged-result re-parse check in
/// `yaml_text` is the backstop for the rest).
fn toml_to_yaml(value: &toml::Value, path: &Path) -> Result<serde_yaml::Value> {
    Ok(match value {
        toml::Value::String(text) => serde_yaml::Value::String(text.clone()),
        toml::Value::Integer(number) => serde_yaml::Value::Number((*number).into()),
        toml::Value::Float(number) if number.is_infinite() => bail!(
            "value {number} for {} cannot be written to YAML without loss",
            path.display()
        ),
        toml::Value::Float(number) => serde_yaml::Value::Number((*number).into()),
        toml::Value::Boolean(flag) => serde_yaml::Value::Bool(*flag),
        toml::Value::Array(items) => serde_yaml::Value::Sequence(
            items
                .iter()
                .map(|item| toml_to_yaml(item, path))
                .collect::<Result<Vec<_>>>()?,
        ),
        toml::Value::Table(table) => {
            let mut mapping = serde_yaml::Mapping::new();
            for (key, child) in table {
                mapping.insert(
                    serde_yaml::Value::String(key.clone()),
                    toml_to_yaml(child, path)?,
                );
            }
            serde_yaml::Value::Mapping(mapping)
        }
        toml::Value::Datetime(datetime) => {
            bail!(
                "datetime {datetime} for {} cannot be written to YAML without loss; refusing to rewrite it",
                path.display()
            );
        }
    })
}

/// The `enabledProviders`/`disabledProviders` string lists of a YAML layer, seeding the enabled
/// list from the account rows when the key is absent, as the TOML path does.
fn yaml_provider_lists(
    path: &Path,
    text: &str,
    account_providers: &[String],
) -> Result<(Vec<String>, Vec<String>)> {
    let root = yaml_root(text).with_context(|| format!("parsing {}", path.display()))?;
    let Some(mapping) = root.as_mapping() else {
        bail!(
            "{}: settings YAML root is not a mapping; refusing to rewrite it",
            path.display()
        );
    };
    check_yaml_string_keys(&root, path)?;
    let enabled_key = serde_yaml::Value::String("enabledProviders".to_owned());
    let enabled = if mapping.contains_key(&enabled_key) {
        yaml_string_list(mapping, "enabledProviders")
    } else {
        account_providers.to_vec()
    };
    Ok((enabled, yaml_string_list(mapping, "disabledProviders")))
}

/// The string entries of the array `key` in a YAML mapping, or none when it is unset.
fn yaml_string_list(mapping: &serde_yaml::Mapping, key: &str) -> Vec<String> {
    if let Some(items) = mapping
        .get(&serde_yaml::Value::String(key.to_owned()))
        .and_then(serde_yaml::Value::as_sequence)
    {
        items
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect()
    } else {
        Vec::new()
    }
}

/// The TOML behavior, verbatim: edit the document `current` (a missing file is an empty document),
/// keeping its comments and decor, then check it as a layer, with the keys this build does not know
/// left out of the check, as a load leaves them out. The text keeps every such key. The load that
/// `config set` runs first names those keys, so the write adds no warning of its own. A reason `why`
/// goes on a comment line above each row it sets.
fn toml_text(
    path: &Path,
    current: &str,
    edits: &[KeyEdit],
    why: Option<&str>,
    validation: Option<(&str, &toml::Value)>,
) -> Result<String> {
    let mut doc = parse_document(path, current)?;
    let before = parse_table(path, current)?;
    let why = why.map(crate::why::comment);
    for (keys, value) in edits {
        // A value that changes no longer has the reason it was written with, so its reason line goes.
        let changed = lookup(&before, keys) != value.as_ref();
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        set_in_document(&mut doc, &keys, value.as_ref(), path)?;
        match (why.as_deref(), value) {
            (Some(why), Some(_)) => set_why(&mut doc, &keys, Some(why)),
            (None, Some(_)) if changed => set_why(&mut doc, &keys, None),
            _ => {}
        }
    }
    let text = doc.to_string();
    check_written(path, &text, validation)?;
    Ok(text)
}

/// Checks the text written to `path` as a settings layer, with `validation` substituted for the
/// key it names in the validation copy only. That lets a raw value that is valid after launch
/// resolution pass without rewriting the file or rerunning a `!command`.
fn check_written(
    path: &Path,
    text: &str,
    validation: Option<(&str, &toml::Value)>,
) -> Result<()> {
    let mut written = parse_table(path, text)?;
    drop_unknown_keys(path, &mut written);
    if let Some((id, value)) = validation {
        replace_dotted(&mut written, id, value.clone());
    }
    check_layer(path, &written)?;
    Ok(())
}

/// Replaces the value at dotted `id` in `table` when the key is there.
fn replace_dotted(table: &mut toml::Table, id: &str, value: toml::Value) {
    let parts: Vec<&str> = id.split('.').collect();
    replace_parts(table, &parts, value);
}

fn replace_parts(table: &mut toml::Table, parts: &[&str], value: toml::Value) {
    let Some((last, parents)) = parts.split_last() else {
        return;
    };
    let mut table = table;
    for part in parents {
        let Some(next) = table.get_mut(*part).and_then(toml::Value::as_table_mut) else {
            return;
        };
        table = next;
    }
    if table.contains_key(*last) {
        table.insert((*last).to_owned(), value);
    }
}

/// The text of the file at `path`, empty when it does not exist.
fn read_text(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn parse_document(path: &Path, text: &str) -> Result<toml_edit::DocumentMut> {
    text.parse()
        .with_context(|| format!("parsing {}", path.display()))
}

fn read_document(path: &Path) -> Result<toml_edit::DocumentMut> {
    parse_document(path, &read_text(path)?)
}

/// Writes `text` to `path` durably, except that the directory flush is left to the returned
/// [`DirFlush`]. A save that changes nothing writes nothing.
fn write_text(path: &Path, text: &str) -> Result<DirFlush> {
    if std::fs::read_to_string(path).is_ok_and(|current| current == text) {
        return Ok(DirFlush::default());
    }
    durable_write_deferred(path, text.as_bytes())
}

/// Sets the key at `keys` to `value`, or removes it when `value` is `None`, creating missing parent
/// tables. A replaced value keeps its leading whitespace and trailing comment, and a replaced table
/// keeps the comments above its header and its place in the file.
fn set_in_document(
    doc: &mut toml_edit::DocumentMut,
    keys: &[&str],
    value: Option<&toml::Value>,
    path: &Path,
) -> Result<()> {
    let Some((last, parents)) = keys.split_last() else {
        bail!("empty settings key");
    };
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for part in parents {
        let item = table.entry(part).or_insert_with(|| {
            let mut created = toml_edit::Table::new();
            created.set_implicit(true);
            toml_edit::Item::Table(created)
        });
        let Some(next) = item.as_table_like_mut() else {
            bail!("`{part}` in {} is not a table", path.display());
        };
        table = next;
    }
    let Some(value) = value else {
        table.remove(last);
        return Ok(());
    };
    if let toml::Value::Table(entry) = value {
        let text = toml::to_string(entry)
            .with_context(|| format!("encoding `{last}` for {}", path.display()))?;
        let parsed: toml_edit::DocumentMut = text
            .parse()
            .with_context(|| format!("encoding `{last}` for {}", path.display()))?;
        let mut new = parsed.into_table();
        if let Some(old) = table.get(last).and_then(toml_edit::Item::as_table) {
            *new.decor_mut() = old.decor().clone();
            if let Some(at) = old.position() {
                new.set_position(at);
            }
        }
        table.insert(last, toml_edit::Item::Table(new));
        return Ok(());
    }
    let mut new: toml_edit::Value = value
        .to_string()
        .parse()
        .with_context(|| format!("encoding `{last}` for {}", path.display()))?;
    match table.get_mut(last) {
        Some(item) => {
            if let Some(old) = item.as_value() {
                *new.decor_mut() = old.decor().clone();
            }
            *item = toml_edit::Item::Value(new);
        }
        None => {
            table.insert(last, toml_edit::Item::Value(new));
        }
    }
    Ok(())
}

/// Puts the reason line `why` right above the row `keys` names, in place of an earlier reason there,
/// or takes the reason line off the row when `why` is `None`: above the `[header]` of a row that is a
/// table, and above the whole line of a row in an inline table. A prefix that would not change is left as it is.
fn set_why(doc: &mut toml_edit::DocumentMut, keys: &[&str], why: Option<&str>) {
    let above = |decor: &mut toml_edit::Decor, unset: &str| {
        let old = decor.prefix().and_then(toml_edit::RawString::as_str).unwrap_or(unset);
        let new = match why {
            Some(why) => with_why(old, why),
            None => without_why(old),
        };
        if new != old {
            decor.set_prefix(new);
        }
    };
    let Some((last, parents)) = keys.split_last() else {
        return;
    };
    let mut table = doc.as_table_mut();
    for part in parents {
        if !table.contains_table(part) {
            if let Some(mut key) = table.key_mut(part) {
                above(key.leaf_decor_mut(), "");
            }
            return;
        }
        let Some(next) = table.get_mut(part).and_then(toml_edit::Item::as_table_mut) else {
            return;
        };
        table = next;
    }
    if let Some(row) = table.get_mut(last).and_then(toml_edit::Item::as_table_mut) {
        above(row.decor_mut(), "\n");
    } else if let Some(mut key) = table.key_mut(last) {
        above(key.leaf_decor_mut(), "");
    }
}

/// The raw string entries of the list setting `id` in the layer `path` resolves to, as the file
/// spells them (no `$VAR` or `!command` resolution), or the empty list when the layer or key is
/// absent. A value that is not an array of strings is an error.
pub(crate) fn raw_string_list(path: &Path, id: &str) -> Result<Vec<String>> {
    let Some((file, text)) = layer_text(path)? else {
        return Ok(Vec::new());
    };
    let table = parse_table(&file, &text)?;
    let keys: Vec<String> = id.split('.').map(str::to_owned).collect();
    let Some(value) = lookup(&table, &keys) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        bail!("`{id}` in {} is not a list of strings", file.display());
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .with_context(|| format!("`{id}` in {}: {item} is not a string", file.display()))
        })
        .collect()
}

/// The string entries of the array `key` in a layer document, or none when it is unset.
fn provider_list(doc: &toml_edit::DocumentMut, key: &str) -> Vec<String> {
    if let Some(array) = doc.get(key).and_then(toml_edit::Item::as_array) {
        array
            .iter()
            .filter_map(|value| value.as_str().map(str::to_owned))
            .collect()
    } else {
        Vec::new()
    }
}
