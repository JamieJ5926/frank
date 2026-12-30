//! The schema-backed config-change API shared by `frank config set`, `frank config schema` and
//! eval's `frank.config.*`: one validation pass over every pair before any file is backed up or
//! written, plus the registry and table-row schema listings.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use frank_config::app::AppDoc;
use frank_config::meta::{Apply, SettingMeta, SettingTy};
use frank_config::model_row::{self, ModelRow};
use frank_types::ThinkingLevel;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    Edit, FILE, Loaded, Origin, edited_text, is_layer_of, lookup, registry, save_scope_by, value_of,
    value_edit,
};

/// What one `set` call did (or would do under `dry_run`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetResult {
    pub applied: bool,
    pub dry_run: bool,
    pub files: Vec<ConfigFile>,
    pub changes: Vec<ConfigChange>,
    pub apply: Option<String>,
    /// What the write could not do as asked, one line each.
    pub warnings: Vec<String>,
    /// The settings with every planned file in place, as validated before any write. In memory only.
    #[serde(skip)]
    pub candidate: Option<Box<Loaded>>,
}

/// One target file's before/after text and diff. `before` and `after` are in-memory only.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigFile {
    pub path: String,
    pub display: String,
    pub diff: String,
    pub backup: Option<String>,
    #[serde(skip)]
    pub before: String,
    #[serde(skip)]
    pub after: String,
}

/// One key change a `set` call makes.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigChange {
    pub key: String,
    pub old: Option<Value>,
    pub new: Value,
    pub file: String,
    pub apply: Option<String>,
}

/// Options for one `set` call.
#[derive(Debug, Clone)]
pub struct SetOpts {
    pub dry_run: bool,
    pub file: Option<String>,
    pub who: String,
    pub catalog_rows: Vec<toml::Table>,
    /// The reason for the change: a comment line above each row it writes, and the change log's `why`.
    pub why: Option<String>,
}

/// Loads the effective settings for `agent_dir` (global layer plus untrusted project layer) and
/// returns it beside the global settings file path.
pub fn load_for_agent(agent_dir: &Path) -> Result<(Loaded, PathBuf), String> {
    let app = frank_config::app::load(|_| Ok(())).map_err(|error| format!("{error:#}"))?;
    let global = agent_dir.join(FILE);
    let project = std::env::current_dir()
        .map_err(|error| format!("current directory: {error}"))?
        .join(&app.project_config_dir)
        .join(FILE);
    let loaded = crate::load(&global, &project, false).map_err(|error| format!("{error:#}"))?;
    Ok((loaded, global))
}

/// Validates every pair in memory, then (unless `dry_run`) backs up and writes each touched file once.
/// `modelRoles.<role>=<id>@<level>` also writes `thinkingLevelsByRole.<role>`, the row that decides the
/// role's level, unless `pairs` sets that row itself. Each row goes to the file that already sets it, and
/// `opts.file` moves only the rows `pairs` names: a level put elsewhere would lose to its present row.
pub fn set(
    agent_dir: &Path,
    global_file: &Path,
    loaded: &Loaded,
    pairs: &[(String, String)],
    opts: &SetOpts,
) -> Result<SetResult, String> {
    let app = frank_config::app::load(|_| Ok(())).map_err(|error| format!("{error:#}"))?;
    // The single write boundary: a lane tool process must never rewrite the live agent dir's settings
    // (settings.toml or a settings.d owner file), whatever its caller convention (eval, CLI or RPC).
    frank_config::app::refuse_lane_live_write("FRANK_LANE_DAEMON_SOCKET", &app)
        .map_err(|error| format!("{error:#}"))?;
    let initial = loaded.rebuild().0;
    let mut working = initial.clone();

    let mut by_file: BTreeMap<PathBuf, Edit> = BTreeMap::new();
    let mut planned: Vec<(String, PathBuf, Apply)> = Vec::new();
    // `modelSets` rows this call touches, by row key: checked once the candidate holds the
    // effective `rolesDir` and the row's final merged value.
    let mut touched_model_sets: BTreeMap<String, String> = BTreeMap::new();
    let mut touched_levels: BTreeMap<String, ThinkingLevel> = BTreeMap::new();

    let mut levels: Vec<(String, String)> = Vec::new();
    for (key, text) in pairs {
        refuse_overridden(loaded, key)?;
        if let Some(role) = key.strip_prefix("modelRoles.")
            && let (_, Some(level)) = crate::task_reviewers::split_model_level(text.trim())
        {
            let row = format!("thinkingLevelsByRole.{role}");
            if !pairs.iter().any(|(key, _)| *key == row) {
                levels.push((row, level.name().to_owned()));
            }
        }
    }

    for (index, (key, text)) in pairs.iter().chain(&levels).enumerate() {
        let row_info = row_table(key);

        let (file, edit, apply) = if let Some(meta) = lookup(key) {
            let target = match &opts.file {
                Some(name) => target_file(agent_dir, global_file, name)?,
                None => plain_target(global_file, loaded, key),
            };
            let target = crate::try_resolved_layer_path(&target).map_err(|error| error.to_string())?;
            let value = plain_value(key, meta, text)?;
            let mut edit = Edit::new();
            edit.set(meta.id, value.clone());
            set_dotted(&mut working, key, value);
            (target, edit, meta.apply)
        } else if let Some((meta, row)) = row_info {
            let table_id = meta.id;
            let row_key = format!("{table_id}.{row}");
            let field_path = key
                .strip_prefix(&format!("{row_key}."))
                .map(str::to_owned);
            let owner = row_owner(loaded, &row_key);
            let target = match (&opts.file, owner) {
                (file, Some(owner)) if file.is_none() || index >= pairs.len() => owner,
                (Some(name), _) => target_file(agent_dir, global_file, name)?,
                (None, _) => crate::settings_d::row_file(global_file, table_id, Some(row))?,
            };
            let target = crate::try_resolved_layer_path(&target).map_err(|error| error.to_string())?;
            if holds_strings(table_id) && field_path.is_some() {
                return Err(format!("`{key}` names one row, with no extra dot"));
            }
            let mut edit = Edit::new();
            let value = match table_id {
                "thinkingLevelsByRole" => {
                    let level = level_value(key, text)?;
                    touched_levels.insert(row.to_owned(), level);
                    edit.set_owned(row_key.clone(), level.name());
                    toml::Value::String(level.name().to_owned())
                }
                "modelRoles" => {
                    let ModelRow::Role { role, model } = model_row::parse(key, text)? else {
                        return Err(format!("`{key}` is not a modelRoles row"));
                    };
                    validate_model_id(agent_dir, text, &opts.catalog_rows)?;
                    edit.set_owned(format!("modelRoles.{role}"), model.clone());
                    toml::Value::String(model)
                }
                "task.presets" => match &field_path {
                    None => {
                        let entry = parse_row_table(key, text)?;
                        validate_preset(row, &entry, &target)?;
                        edit.set_owned(row_key.clone(), toml::Value::Table(entry.clone()));
                        toml::Value::Table(entry)
                    }
                    Some(field_path) => {
                        ensure_field_path(key, field_path)?;
                        let value = parse_value_text(text)?;
                        let mut merged_row = table_at(&working, &row_key)
                            .cloned()
                            .unwrap_or_default();
                        insert_dotted(&mut merged_row, field_path, value.clone());
                        validate_preset(row, &merged_row, &target)?;
                        edit.set_owned(format!("{row_key}.{field_path}"), value.clone());
                        value
                    }
                },
                "modelSets" => match &field_path {
                    None => {
                        let entry = parse_row_table(key, text)?;
                        edit.set_owned(row_key.clone(), toml::Value::Table(entry.clone()));
                        toml::Value::Table(entry)
                    }
                    Some(role) => {
                        ensure_field_path(key, role)?;
                        let value = parse_value_text(text)?;
                        if value.as_str().is_none() {
                            return Err(format!("{key}: expected a model id string"));
                        }
                        edit.set_owned(format!("{row_key}.{role}"), value.clone());
                        value
                    }
                },
                _ => match &field_path {
                    None => {
                        let entry = parse_row_table(key, text)?;
                        edit.set_owned(row_key.clone(), toml::Value::Table(entry.clone()));
                        toml::Value::Table(entry)
                    }
                    Some(field_path) => {
                        ensure_field_path(key, field_path)?;
                        let value = parse_value_text(text)?;
                        edit.set_owned(format!("{row_key}.{field_path}"), value.clone());
                        value
                    }
                },
            };
            set_dotted(&mut working, key, value);
            if table_id == "modelSets" {
                touched_model_sets.insert(row_key, row.to_owned());
            }
            (target, edit, meta.apply)
        } else {
            return Err(format!(
                "unknown settings key `{key}`; use a registry key, modelRoles.<role>, thinkingLevelsByRole.<role>, task.presets.<name>[.<field>], or modelSets.<name>[.<role>]"
            ));
        };

        by_file.entry(file.clone()).or_default().merge(edit);
        planned.push((key.clone(), file, apply));
    }
    if let Some(why) = &opts.why {
        for edit in by_file.values_mut() {
            edit.set_why(why);
        }
    }
    // A level is checked against the model its role has once every pair is in place. A role with no
    // `modelRoles` row, or a row the catalog does not hold, gives no levels to check against.
    if !touched_levels.is_empty() {
        let rows = frank_ai::catalog::load_merged_with(agent_dir, &opts.catalog_rows)
            .map_err(|error| format!("{error:#}"))?;
        for (role, level) in &touched_levels {
            if let Some(model) = get_dotted(&working, &format!("modelRoles.{role}")).and_then(toml::Value::as_str)
                && let Ok(row) =
                    frank_ai::catalog::find_in_rows(&rows, crate::task_reviewers::split_model_level(model).0)
            {
                check_level(&row, *level)?;
            }
        }
    }

    // Render and validate every resulting file before any backup or write happens.
    let mut rendered = Vec::new();
    let mut written_tables: Vec<(PathBuf, toml::Table)> = Vec::new();
    for (path, edit) in &by_file {
        let (before, current) = match fs::read_to_string(path) {
            Ok(text) => {
                let current = Some(text.clone());
                (text, current)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (String::new(), None),
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
        };
        let after = edited_text(path, current.as_deref(), edit).map_err(|error| format!("{error:#}"))?;
        // Unknown keys the file already holds stay; one this command adds is refused, naming the key.
        let known_before = crate::layer_read::unknown_keys_in(path, &before).map_err(|error| format!("{error:#}"))?;
        if let Some(key) = crate::layer_read::unknown_keys_in(path, &after)
            .map_err(|error| format!("{error:#}"))?
            .into_iter()
            .find(|key| !known_before.contains(key))
        {
            return Err(format!(
                "unknown settings key `{}` in {}: not written; the settings file keeps only the unknown keys it already had",
                key.join("."),
                path.display()
            ));
        }
        let table = crate::layer_read::check_text(path, &after).map_err(|error| format!("{error:#}"))?;
        written_tables.push((path.clone(), table));
        rendered.push((path, edit, before, after));
    }
    let candidate = loaded
        .check_candidate(agent_dir, &written_tables)
        .map_err(|error| format!("{error:#}"))?;
    // Each touched `modelSets` row is checked against the candidate's effective `rolesDir` and the
    // row's final merged value, so a call that also moves `rolesDir` sees the new folder. The
    // candidate holds the effective rows: a later whole-table write may have replaced the row.
    let roots = role_roots(agent_dir, &app, &candidate.settings.roles_dir);
    for name in touched_model_sets.values() {
        let Some(set) = candidate.settings.model_sets.get(name) else {
            continue;
        };
        let entry: toml::Table = set
            .iter()
            .map(|(role, model)| (role.clone(), toml::Value::String(model.clone())))
            .collect();
        crate::model_sets::check_entry(name, &entry, agent_dir, &roots)
            .map_err(|error| format!("{error:#}"))?;
    }
    check_references(agent_dir, loaded, &candidate, pairs, &opts.catalog_rows)?;

    let mut files = Vec::new();
    let mut warnings = Vec::new();
    for (path, edit, before, after) in rendered {
        let mut backup = None;
        if !opts.dry_run {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)
                    .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
            }
            backup = frank_config::model_row::backup(path)?.map(|p| p.display().to_string());
            save_scope_by(path, edit, &opts.who).map_err(|error| format!("{error:#}"))?;
        }
        let display = crate::settings_d::display_path(agent_dir, path);
        // A YAML layer takes no reason line, and the change log has a row only for a changed value.
        if edit.why.is_some() && crate::writeback::is_yaml(path) {
            warnings.push(if before == after {
                format!("{display} is YAML and already holds the value: the reason was not recorded")
            } else {
                format!("{display} is YAML: the reason is in the change log only, not above the row")
            });
        }
        files.push(ConfigFile {
            path: path.display().to_string(),
            diff: frank_config::model_verbs::diff(Path::new(&display), &before, &after),
            display,
            backup,
            before,
            after,
        });
    }

    let mut changes = Vec::new();
    let mut strictest: Option<Apply> = None;
    for (key, file, apply) in &planned {
        strictest = Some(match strictest {
            Some(current) if apply_rank(current) >= apply_rank(*apply) => current,
            _ => *apply,
        });
        changes.push(ConfigChange {
            key: key.clone(),
            old: get_dotted(&initial, key).map(toml_to_json),
            new: get_dotted(&working, key).map(toml_to_json).unwrap_or(Value::Null),
            file: file.display().to_string(),
            apply: Some(takes_effect_label(*apply).to_owned()),
        });
    }

    Ok(SetResult {
        applied: !opts.dry_run,
        dry_run: opts.dry_run,
        files,
        changes,
        apply: strictest.map(|a| takes_effect_label(a).to_owned()),
        warnings,
        candidate: Some(Box::new(candidate)),
    })
}

/// Registry schema rows (or table-row schema rows) matching `prefix`, in the `frank config schema --json` shape.
pub fn schema_json(
    agent_dir: &Path,
    loaded: &Loaded,
    prefix: Option<&str>,
) -> Result<Value, String> {
    let app = frank_config::app::load(|_| Ok(())).map_err(|error| format!("{error:#}"))?;
    let global_file = agent_dir.join(FILE);
    let mut rows = Vec::new();

    if let Some(p) = prefix
        && let Some((table_meta, row_key, field_path)) = row_prefix(p)
    {
        let effective = loaded.rebuild().0;
        rows.push(row_schema_entry(
            agent_dir,
            loaded,
            &effective,
            &global_file,
            table_meta,
            p,
            &row_key,
            field_path.as_deref(),
        ));
        return Ok(json!({"schema_version": 1, "settings": rows}));
    }

    for meta in registry() {
        if let Some(p) = prefix
            && !under_prefix(meta.id, p)
        {
            continue;
        }
        rows.push(registry_row(
            agent_dir,
            loaded,
            &global_file,
            &app,
            meta,
            true,
        )?);
    }
    Ok(json!({"schema_version": 1, "settings": rows}))
}

/// Current values for the registry or table-row rows matching `prefix`.
pub fn get_json(
    agent_dir: &Path,
    loaded: &Loaded,
    prefix: Option<&str>,
) -> Result<Value, String> {
    let app = frank_config::app::load(|_| Ok(())).map_err(|error| format!("{error:#}"))?;
    let global_file = agent_dir.join(FILE);
    let mut rows = Vec::new();

    if let Some(p) = prefix
        && let Some((table_meta, row_key, _field_path)) = row_prefix(p)
    {
        let effective = loaded.rebuild().0;
        let source_id = if loaded.origin(&row_key).is_some() { row_key.as_str() } else { p };
        let file = loaded
            .source(&row_key)
            .or_else(|| loaded.source(p))
            .map(|path| crate::settings_d::display_path(agent_dir, path));
        rows.push(json!({
            "id": p,
            "value": row_value_render(&effective, p),
            "source": source_label(loaded, agent_dir, &global_file, source_id),
            "file": file,
            "project_settable": table_meta.project_settable,
        }));
        return Ok(json!({"schema_version": 1, "settings": rows}));
    }

    for meta in registry() {
        if let Some(p) = prefix
            && !under_prefix(meta.id, p)
        {
            continue;
        }
        let raw = value_of(&loaded.settings, &app, meta.id).map_err(|error| format!("{error:#}"))?;
        let value = if credential(meta.id) { mask(&raw) } else { raw };
        rows.push(json!({
            "id": meta.id,
            "value": value,
            "source": source_label(loaded, agent_dir, &global_file, meta.id),
            "file": loaded.source(meta.id).map(|path| crate::settings_d::display_path(agent_dir, path)),
            "project_settable": meta.project_settable,
        }));
    }
    Ok(json!({"schema_version": 1, "settings": rows}))
}

/// Whether the dotted `id` is `prefix` or a key below it.
pub(crate) fn under_prefix(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

fn plain_target(global_file: &Path, loaded: &Loaded, key: &str) -> PathBuf {
    match loaded.source(key) {
        Some(p) if !is_layer_of(p, global_file) => p.to_path_buf(),
        _ => global_file.to_path_buf(),
    }
}

fn row_owner(loaded: &Loaded, row_key: &str) -> Option<PathBuf> {
    if let Some(Origin::File(path)) = loaded.origin(row_key) {
        return Some(path.clone());
    }
    let prefix = format!("{row_key}.");
    let leaf = loaded.leaves().into_keys().find(|key| key.starts_with(&prefix))?;
    match loaded.origin(&leaf) {
        Some(Origin::File(path)) => Some(path.clone()),
        _ => None,
    }
}

fn target_file(agent_dir: &Path, global_file: &Path, name: &str) -> Result<PathBuf, String> {
    if name == FILE {
        return Ok(global_file.to_path_buf());
    }
    let ok = name.ends_with(".toml")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && !name.contains(".bak")
        && !name.starts_with('.')
        && name != FILE;
    if !ok {
        return Err(format!(
            "invalid config file `{name}`; allowed: `settings.toml` or a plain `<name>.toml` in settings.d (no `/`, no `..`, no leading dot, no `.bak`)"
        ));
    }
    Ok(agent_dir.join("settings.d").join(name))
}

/// `(table_meta, row)` when `key` is below a registry Table setting and names a row.
fn row_table(key: &str) -> Option<(&'static SettingMeta, &str)> {
    let mut best: Option<(&SettingMeta, &str)> = None;
    for meta in registry() {
        if !matches!(meta.ty, SettingTy::Table(_)) {
            continue;
        }
        let Some(rest) = key.strip_prefix(meta.id).and_then(|r| r.strip_prefix('.')) else {
            continue;
        };
        let row = rest.split('.').next().unwrap_or("");
        if row.is_empty() {
            continue;
        }
        if best.is_none_or(|(table, _)| meta.id.len() > table.id.len()) {
            best = Some((meta, row));
        }
    }
    best
}

/// `(table_meta, row_key, field_path)` when `prefix` names a row or field below a Table setting.
fn row_prefix(prefix: &str) -> Option<(&'static SettingMeta, String, Option<String>)> {
    let (table_meta, row) = row_table(prefix)?;
    let table_id = table_meta.id;
    let row_key = format!("{table_id}.{row}");
    let field = prefix
        .strip_prefix(&format!("{row_key}."))
        .filter(|field| !field.is_empty())
        .map(str::to_owned);
    if prefix != row_key && field.is_none() {
        return None;
    }
    if holds_strings(table_id) && field.is_some() {
        return None;
    }
    Some((table_meta, row_key, field))
}

/// Whether each row of the table `table_id` that `config set` writes is one string, with no field below it.
fn holds_strings(table_id: &str) -> bool {
    matches!(table_id, "modelRoles" | "thinkingLevelsByRole")
}

/// The one level name, bare or quoted, that `text` gives the row `key`.
fn level_value(key: &str, text: &str) -> Result<ThinkingLevel, String> {
    parse_value_text(text)
        .ok()
        .as_ref()
        .and_then(toml::Value::as_str)
        .and_then(ThinkingLevel::from_name)
        .ok_or_else(|| {
            format!("{key}: unknown thinking level {text:?}; valid levels: off, minimal, low, medium, high, xhigh, max")
        })
}

fn plain_value(key: &str, meta: &SettingMeta, text: &str) -> Result<toml::Value, String> {
    match value_edit(key, text) {
        Ok(_) => match meta.ty {
            SettingTy::Bool => text
                .parse::<bool>()
                .map(toml::Value::Boolean)
                .map_err(|_| format!("{key}: expected bool (true or false), got {text:?}")),
            SettingTy::Int => text
                .parse::<i64>()
                .map(toml::Value::Integer)
                .map_err(|_| format!("{key}: expected integer, got {text:?}")),
            SettingTy::Float => text
                .parse::<f64>()
                .map(toml::Value::Float)
                .map_err(|_| format!("{key}: expected number, got {text:?}")),
            SettingTy::List(_) | SettingTy::Table(_) => {
                let wrapped = format!("v = {text}");
                if let Ok(mut table) = wrapped.parse::<toml::Table>()
                    && let Some(value) = table.remove("v")
                    && value_fits(meta.ty, &value)
                {
                    return Ok(value);
                }
                if matches!(meta.ty, SettingTy::Table(_))
                    && let Ok(table) = model_row::parse_table(key, text)
                {
                    return Ok(toml::Value::Table(table));
                }
                // `value_edit` also accepts a bare comma string list `[read,find]`.
                if let Some(inner) = text
                    .trim()
                    .strip_prefix('[')
                    .and_then(|s| s.strip_suffix(']'))
                    && matches!(meta.ty, SettingTy::List(_))
                {
                    return Ok(toml::Value::Array(
                        inner
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| toml::Value::String(s.to_owned()))
                            .collect(),
                    ));
                }
                Err(format!("{key}: expected {}, got {text:?}", meta.ty.name()))
            }
            _ => Ok(toml::Value::String(text.to_owned())),
        },
        Err(first) => {
            if matches!(meta.ty, SettingTy::Table(_))
                && let Ok(table) = model_row::parse_table(key, text)
            {
                return Ok(toml::Value::Table(table));
            }
            if let Ok(json_value) = serde_json::from_str::<Value>(text) {
                let value = json_to_toml(json_value)?;
                let enum_ok = match meta.ty {
                    SettingTy::Enum(values) => value
                        .as_str()
                        .is_some_and(|s| values.contains(&s)),
                    _ => true,
                };
                if value_fits(meta.ty, &value) && enum_ok {
                    return Ok(value);
                }
                return Err(format!("{key}: expected {}, got {text:?}", meta.ty.name()));
            }
            Err(format!("{first:#}"))
        }
    }
}

fn value_fits(ty: SettingTy, value: &toml::Value) -> bool {
    match ty {
        SettingTy::Bool => value.is_bool(),
        SettingTy::Int => value.is_integer(),
        SettingTy::Float => value.is_float() || value.is_integer(),
        SettingTy::Str | SettingTy::Path | SettingTy::Themes | SettingTy::Enum(_) => value.is_str(),
        SettingTy::List(_) => value.is_array(),
        SettingTy::Table(_) => value.is_table(),
    }
}

fn parse_value_text(text: &str) -> Result<toml::Value, String> {
    let trimmed = text.trim();
    let wrapped = format!("v = {trimmed}");
    if let Ok(mut table) = wrapped.parse::<toml::Table>()
        && table.len() == 1
        && let Some(value) = table.remove("v")
    {
        return Ok(value);
    }
    if let Ok(json_value) = serde_json::from_str::<Value>(trimmed) {
        return json_to_toml(json_value);
    }
    // Bare unquoted tokens (model ids such as `provider/id`) are strings when they hold no
    // whitespace and do not look like a broken table, array or quoted string.
    let looks_broken = trimmed.is_empty()
        || trimmed.starts_with(['{', '[', '"', '\''])
        || trimmed.chars().any(char::is_whitespace);
    if looks_broken {
        return Err(format!("expected a TOML or JSON value, got {text:?}"));
    }
    Ok(toml::Value::String(trimmed.to_owned()))
}

fn parse_row_table(key: &str, text: &str) -> Result<toml::Table, String> {
    if let Ok(table) = model_row::parse_table(key, text) {
        return Ok(table);
    }
    match parse_value_text(text)? {
        toml::Value::Table(table) => Ok(table),
        _ => Err(format!("{key}: expected a table value")),
    }
}

fn json_to_toml(value: Value) -> Result<toml::Value, String> {
    Ok(match value {
        Value::Null => return Err("null is not a settings value".to_owned()),
        Value::Bool(b) => toml::Value::Boolean(b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                toml::Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                toml::Value::Float(f)
            } else {
                return Err(format!("number {n} is out of range"));
            }
        }
        Value::String(s) => toml::Value::String(s),
        Value::Array(items) => {
            toml::Value::Array(items.into_iter().map(json_to_toml).collect::<Result<Vec<_>, _>>()?)
        }
        Value::Object(map) => {
            let mut table = toml::Table::new();
            for (k, v) in map {
                table.insert(k, json_to_toml(v)?);
            }
            toml::Value::Table(table)
        }
    })
}

fn toml_to_json(value: &toml::Value) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn check_references(
    agent_dir: &Path,
    loaded: &Loaded,
    candidate: &Loaded,
    pairs: &[(String, String)],
    catalog_rows: &[toml::Table],
) -> Result<(), String> {
    let candidate = &candidate.settings;
    let provider = if pairs.iter().any(|(key, _)| key == "defaultProvider") {
        candidate.default_provider.as_deref()
    } else {
        loaded.settings.default_provider.as_deref()
    }
    .filter(|provider| !provider.is_empty());
    for (key, _text) in pairs {
        match key.as_str() {
            "defaultModel"
                if let Some(value) = candidate.default_model.as_deref()
                    && !value.is_empty() =>
            {
                check_default_model(agent_dir, catalog_rows, provider, value)?;
            }
            "activeProfile" | "printProfile" => {
                let name = if key == "activeProfile" {
                    &candidate.active_profile
                } else {
                    &candidate.print_profile
                };
                if !name.is_empty() && name != "default" {
                    let seed = crate::assets::seed_dir(&loaded.settings)
                        .map_err(|error| format!("{error:#}"))?;
                    let profiles = frank_loader::profile::Profiles::load(agent_dir, &seed);
                    if !profiles.all().any(|profile| profile.name == name.as_str()) {
                        let cause = profiles
                            .error(name)
                            .map(|error| format!(": {error}"))
                            .unwrap_or_default();
                        return Err(format!(
                            "no profile named `{name}` for {key}{cause}; `frank profile list` lists the profiles"
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_default_model(
    agent_dir: &Path,
    catalog_rows: &[toml::Table],
    provider: Option<&str>,
    value: &str,
) -> Result<(), String> {
    let rows = frank_ai::catalog::load_merged_with(agent_dir, catalog_rows)
        .map_err(|error| format!("{error:#}"))?;
    let prefixed = provider
        .filter(|_| !value.contains('/'))
        .map(|provider| format!("{provider}/{value}"));
    let id = prefixed.as_deref().unwrap_or(value);
    let Err(error) = frank_ai::catalog::find_in_rows(&rows, id) else {
        return Ok(());
    };
    // The full list of configured ids is too long to print; an ambiguous id's choices are not.
    let choices = if rows.iter().filter(|row| row.model.id == id).count() > 1 {
        format!(": {error:#}")
    } else {
        String::new()
    };
    let looked_up = prefixed
        .as_deref()
        .map(|id| format!(" (looked up as `{id}` under defaultProvider)"))
        .unwrap_or_default();
    Err(format!(
        "unknown model `{value}` for defaultModel{looked_up}{choices}; `frank model` lists the models"
    ))
}

fn validate_model_id(
    agent_dir: &Path,
    model: &str,
    catalog_rows: &[toml::Table],
) -> Result<(), String> {
    if let Some(error) = crate::task_reviewers::model_level_error(model) {
        return Err(error);
    }
    let (id, level) = crate::task_reviewers::split_model_level(model);
    let rows = frank_ai::catalog::load_merged_with(agent_dir, catalog_rows)
        .map_err(|error| format!("{error:#}"))?;
    let row = frank_ai::catalog::find_in_rows(&rows, id).map_err(|error| format!("{error:#}"))?;
    level.map_or(Ok(()), |level| check_level(&row, level))
}

/// Refuses a level the model does not have, naming the ones it has.
fn check_level(row: &frank_ai::catalog::ModelRow, level: ThinkingLevel) -> Result<(), String> {
    let levels = frank_ai::catalog::supported_levels(row);
    if levels.contains(&level) {
        return Ok(());
    }
    let names: Vec<&str> = levels.iter().map(|level| level.name()).collect();
    Err(format!(
        "{}/{} does not support thinking level `{}`; it has: {}",
        row.model.provider,
        row.model.id,
        level.name(),
        names.join(", ")
    ))
}

fn validate_preset(name: &str, row: &toml::Table, path: &Path) -> Result<(), String> {
    crate::task::LaunchPreset::deserialize(toml::Value::Table(row.clone()))
        .map_err(|error| format!("task.presets.{name}: {error}"))?;
    let mut presets = toml::Table::new();
    presets.insert(name.to_owned(), toml::Value::Table(row.clone()));
    let mut task_table = toml::Table::new();
    task_table.insert("presets".to_owned(), toml::Value::Table(presets));
    let mut wrapper = toml::Table::new();
    wrapper.insert(concat!("ta", "sk").to_owned(), toml::Value::Table(task_table));
    crate::check_layer(path, &wrapper).map_err(|error| format!("{error:#}"))
}

/// The most `extends` links a seat chain may hold, the same bound the runtime's role roots use.
const MAX_EXTENDS_DEPTH: usize = 4;

fn role_roots(agent_dir: &Path, app: &AppDoc, roles_dir: &str) -> frank_loader::RoleRoots {
    let project = std::env::current_dir()
        .ok()
        .map(|cwd| cwd.join(&app.project_config_dir));
    frank_loader::RoleRoots {
        agent_dir: agent_dir.to_path_buf(),
        project: None,
        untrusted_project: project,
        roles: roles_dir.to_owned(),
        agents: app.agents_dir_name.clone(),
        max_extends_depth: MAX_EXTENDS_DEPTH,
    }
}

fn ensure_field_path(key: &str, field_path: &str) -> Result<(), String> {
    if field_path.is_empty() || field_path.split('.').any(str::is_empty) {
        return Err(format!("`{key}` has an empty field name"));
    }
    Ok(())
}

/// Refuses a key whose loaded origin is a profile or the --config overlay.
pub fn refuse_overridden(loaded: &Loaded, key: &str) -> Result<(), String> {
    let mut origin = loaded.origin(key);
    if origin.is_none() {
        let prefix = format!("{key}.");
        if let Some(leaf) = loaded.leaves().keys().find(|leaf| leaf.starts_with(&prefix)) {
            origin = loaded.origin(leaf);
        }
    }
    match origin {
        Some(Origin::Profile(profile)) => Err(format!(
            "{key} is set by profile {profile}; frank config set writes layer files, so edit that profile instead"
        )),
        Some(Origin::Overlay) => Err(format!(
            "{key} is set by the --config overlay of this run; frank config set cannot change it"
        )),
        Some(Origin::File(_)) | None => Ok(()),
    }
}

fn insert_dotted(table: &mut toml::Table, path: &str, value: toml::Value) {
    let parts: Vec<&str> = path.split('.').collect();
    insert_parts(table, &parts, value);
}

fn insert_parts(table: &mut toml::Table, parts: &[&str], value: toml::Value) {
    let [head, rest @ ..] = parts else { return };
    if rest.is_empty() {
        table.insert((*head).to_owned(), value);
        return;
    }
    let child = table
        .entry((*head).to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if !child.is_table() {
        *child = toml::Value::Table(toml::Table::new());
    }
    if let Some(inner) = child.as_table_mut() {
        insert_parts(inner, rest, value);
    }
}

fn set_dotted(table: &mut toml::Table, path: &str, value: toml::Value) {
    insert_dotted(table, path, value);
}

fn get_dotted<'a>(table: &'a toml::Table, path: &str) -> Option<&'a toml::Value> {
    let mut parts = path.split('.');
    let first = parts.next()?;
    let mut current = table.get(first)?;
    for part in parts {
        current = current.as_table()?.get(part)?;
    }
    Some(current)
}

fn table_at<'a>(table: &'a toml::Table, path: &str) -> Option<&'a toml::Table> {
    get_dotted(table, path)?.as_table()
}

fn apply_rank(apply: Apply) -> u8 {
    match apply {
        Apply::Live => 0,
        Apply::NextTurn => 1,
        Apply::NewAgent => 2,
        Apply::NewProcess => 3,
    }
}

fn takes_effect_label(apply: Apply) -> &'static str {
    match apply {
        Apply::Live => "as soon as /reload returns",
        Apply::NextTurn => "on the next turn after /reload",
        Apply::NewAgent => {
            "after /reload, when the next agent is built (a new session or a task child), never in a running agent"
        }
        Apply::NewProcess => "only when the process starts",
    }
}

/// The layer that sets the dotted `id`, in the words `frank config show` prints in its parentheses.
pub fn source_label(loaded: &Loaded, agent_dir: &Path, global_file: &Path, id: &str) -> String {
    let settings_d = crate::settings_d::settings_d_dir(global_file);
    match loaded.origin(id) {
        None if id == "defaultModel" => "app".to_owned(),
        None => "builtin".to_owned(),
        Some(Origin::Profile(name)) => format!("profile:{name}"),
        Some(Origin::Overlay) => "overlay".to_owned(),
        Some(Origin::File(path)) if is_layer_of(path, global_file) => "global".to_owned(),
        Some(Origin::File(path)) if path.strip_prefix(&settings_d).is_ok() => {
            crate::settings_d::display_path(agent_dir, path)
        }
        Some(Origin::File(_)) => "project".to_owned(),
    }
}

fn credential(id: &str) -> bool {
    let name = id.rsplit('.').next().unwrap_or(id);
    matches!(name, "apiKey" | "apiKeyCommand" | "token" | "secret" | "password")
}

fn mask(raw: &str) -> String {
    if raw.is_empty() || raw == "unset" {
        "unset".to_owned()
    } else {
        "set".to_owned()
    }
}

fn registry_row(
    agent_dir: &Path,
    loaded: &Loaded,
    global_file: &Path,
    app: &AppDoc,
    meta: &SettingMeta,
    schema: bool,
) -> Result<Value, String> {
    let raw = value_of(&loaded.settings, app, meta.id).map_err(|error| format!("{error:#}"))?;
    let value = if credential(meta.id) { mask(&raw) } else { raw };
    let mut map = Map::new();
    map.insert("id".to_owned(), Value::String(meta.id.to_owned()));
    map.insert("kind".to_owned(), Value::String("setting".to_owned()));
    map.insert("value".to_owned(), Value::String(value));
    map.insert("source".to_owned(), Value::String(source_label(loaded, agent_dir, global_file, meta.id)));
    map.insert("project_settable".to_owned(), Value::Bool(meta.project_settable));
    if !meta.ty.name().is_empty() {
        map.insert("type".to_owned(), Value::String(meta.ty.name().to_owned()));
    }
    if !meta.doc.is_empty() {
        map.insert("doc".to_owned(), Value::String(meta.doc.to_owned()));
    }
    map.insert("default".to_owned(), Value::String(meta.default.to_owned()));
    if schema {
        map.insert("takes_effect".to_owned(), Value::String(takes_effect_label(meta.apply).to_owned()));
    }
    if let Some(path) = loaded.source(meta.id) {
        map.insert(
            "file".to_owned(),
            Value::String(crate::settings_d::display_path(agent_dir, path)),
        );
    }
    Ok(Value::Object(map))
}

fn row_value_render(effective: &toml::Table, key: &str) -> String {
    match get_dotted(effective, key) {
        Some(toml::Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(&toml_to_json(other)).unwrap_or_default(),
        None => String::new(),
    }
}

fn row_fields(table_id: &str, existing: Option<&toml::Value>) -> Vec<Value> {
    if table_id == "task.presets" {
        return [
            ("model", "string", "Catalog model id"),
            ("effort", "string", "Thinking level"),
            ("width", "string", "Worker width name"),
            ("solutionSpace", "string", "Delegable setting"),
            ("budget", "table", "Spawn budget axes"),
            ("agent", "string", "Seat name"),
            ("panel", "list", "Catalog model ids for the review panel"),
            ("playbooks", "list", "Playbooks this preset may be used with"),
        ]
        .into_iter()
        .map(|(name, ty, doc)| json!({"name": name, "type": ty, "doc": doc}))
        .collect();
    }
    if table_id == "modelRoles" {
        return Vec::new();
    }
    match existing.and_then(toml::Value::as_table) {
        Some(table) => table
            .iter()
            .map(|(name, value)| {
                let ty = match value {
                    toml::Value::String(_) => "string",
                    toml::Value::Integer(_) => "integer",
                    toml::Value::Float(_) => "number",
                    toml::Value::Boolean(_) => "bool",
                    toml::Value::Array(_) => "list",
                    _ => "table",
                };
                json!({"name": name, "type": ty})
            })
            .collect(),
        None => Vec::new(),
    }
}

fn row_schema_entry(
    agent_dir: &Path,
    loaded: &Loaded,
    effective: &toml::Table,
    global_file: &Path,
    table_meta: &SettingMeta,
    id: &str,
    row_key: &str,
    field_path: Option<&str>,
) -> Value {
    let source_id = if loaded.origin(row_key).is_some() { row_key } else { id };
    let ty = if field_path.is_some() || holds_strings(table_meta.id) { "string" } else { "table" };
    let mut map = Map::new();
    map.insert("id".to_owned(), Value::String(id.to_owned()));
    map.insert("kind".to_owned(), Value::String("setting".to_owned()));
    map.insert("value".to_owned(), Value::String(row_value_render(effective, id)));
    map.insert("source".to_owned(), Value::String(source_label(loaded, agent_dir, global_file, source_id)));
    map.insert("project_settable".to_owned(), Value::Bool(table_meta.project_settable));
    map.insert("type".to_owned(), Value::String(ty.to_owned()));
    if !table_meta.doc.is_empty() {
        map.insert("doc".to_owned(), Value::String(table_meta.doc.to_owned()));
    }
    map.insert("default".to_owned(), Value::String(table_meta.default.to_owned()));
    map.insert("takes_effect".to_owned(), Value::String(takes_effect_label(table_meta.apply).to_owned()));
    map.insert("fields".to_owned(), Value::Array(row_fields(table_meta.id, get_dotted(effective, row_key))));
    if let Some(path) = loaded.source(row_key).or_else(|| loaded.source(id)) {
        map.insert(
            "file".to_owned(),
            Value::String(crate::settings_d::display_path(agent_dir, path)),
        );
    }
    Value::Object(map)
}
