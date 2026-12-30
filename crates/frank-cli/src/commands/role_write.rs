//! The write contract shared by `frank role set|swap|new|clone|rm`. A verb plans its edits as
//! [`FileEdit`]s; [`run`] backs each file up, applies the edit, reloads the role, and puts the files
//! back when an edit fails or a role no longer loads. `--dry-run` applies the same edits to scratch
//! copies and prints the diff, so nothing is written and no backup is made. `model replace` also returns
//! its rows, which [`finish`] prints as one table in place of the change lines and the diff.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use frank_ai::accounts::{AccountCredential, AccountsFile, ChainConfig};
use frank_ai::catalog::{self, ModelRow};
use frank_config::{model_row, seat_file};
use frank_lane_commands::lane_cmd::LaneMove;
use frank_rpc::protocol::LaneRow;
use frank_runtime::runtime::setup::Setup;
use frank_settings::{Origin, Settings, save_table_row_by};
use frank_types::ThinkingLevel;
use serde_json::{Value, json};

use super::config::layer_file;

/// Why a verb stopped. Exit 2 is bad input; exit 3 is a change that does not validate or does not
/// load after it is written.
pub(crate) enum Refusal {
    Input(String),
    Invalid(String),
}

impl Refusal {
    fn exit(&self) -> ExitCode {
        match self {
            Refusal::Input(_) => ExitCode::from(2),
            Refusal::Invalid(_) => ExitCode::from(3),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Input(message) | Refusal::Invalid(message) => f.write_str(message),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Opts {
    pub dry_run: bool,
    pub json: bool,
}

#[derive(Clone)]
pub(crate) struct Change {
    pub file: PathBuf,
    pub key: String,
    pub old: String,
    pub new: String,
}

/// One settings table row a plan writes: `(table, role, value)`, such as `("modelRoles", role, model)`.
pub(crate) type TableRow = (&'static str, String, String);

/// Makes one file's edit: the closure takes the file's path and changes the file there.
pub(crate) type Apply = Box<dyn Fn(&Path) -> Result<(), String>>;

pub(crate) struct FileEdit {
    pub file: PathBuf,
    pub changes: Vec<Change>,
    pub apply: Apply,
}

pub(crate) struct Plan {
    pub edits: Vec<FileEdit>,
    /// A folder the plan creates. A failed write removes it whole.
    pub created_dir: Option<PathBuf>,
    pub warnings: Vec<String>,
}

pub(crate) struct Outcome {
    pub changes: Vec<Change>,
    pub backup: Option<PathBuf>,
    pub warnings: Vec<String>,
    pub diff: String,
    /// The rows `model replace` plans, for its table. Other verbs leave it empty.
    pub rows: Vec<Row>,
    /// Each file a write touched, with its backup, `None` when the write made the file. `provider off` records them.
    pub backups: Vec<(PathBuf, Option<PathBuf>)>,
    /// The keys `provider off` changed, with the value each held and the value each takes.
    pub keys: Vec<KeyChange>,
    /// The live lanes a `model replace` or `provider off` moved, printed after the table.
    pub lane_moves: Vec<LaneMove>,
}

/// One entry a `model replace` changes: the place it shows as (file and key), the role it names, and
/// its text before and after. An entry no catalog row lines up with has `NO_MATCH` as its after text.
pub(crate) struct Row {
    pub place: String,
    pub role: String,
    pub before: String,
    pub after: String,
}

/// One key a write changed in one file: the segments of its path, and the value it held before and the value it
/// takes. `provider off` keeps these so `provider on` can put them back.
pub(crate) struct KeyChange {
    pub file: PathBuf,
    pub path: Vec<String>,
    pub before: Value,
    pub after: Value,
}

/// A role and the loader problems it had before the write. A write that adds a problem is undone.
pub(crate) type Check = (String, Vec<String>);

struct Done {
    file: PathBuf,
    backup: Option<PathBuf>,
    created: bool,
}

pub(crate) fn load(trust_override: Option<bool>) -> Result<Setup, Refusal> {
    Setup::load(trust_override).map_err(|error| Refusal::Invalid(format!("{error:#}")))
}

/// `load` without installing the message hub or printing the warnings, for a verb whose dry run must
/// not create `$agent/msg`.
pub(crate) fn load_quiet(trust_override: Option<bool>) -> Result<Setup, Refusal> {
    let cwd = std::env::current_dir().map_err(|error| Refusal::Invalid(error.to_string()))?;
    Setup::load_quiet_in(cwd, trust_override)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))
}

/// The catalog row a model id names: `provider/id`, or a bare id that is unique in the catalog.
pub(crate) fn catalog_row(setup: &Setup, model: &str) -> Result<ModelRow, Refusal> {
    Ok(catalog_row_at_level(setup, model)?.0)
}

/// [`catalog_row`] plus the thinking level an `id@level` entry carries, when it carries one.
/// A bad level is refused here, so no surface accepts `id@ultra` by stripping blindly.
pub(crate) fn catalog_row_at_level(
    setup: &Setup,
    model: &str,
) -> Result<(ModelRow, Option<ThinkingLevel>), Refusal> {
    if let Some(error) = frank_settings::task_reviewers::model_level_error(model) {
        return Err(Refusal::Invalid(error));
    }
    let (id, level) = frank_settings::task_reviewers::split_model_level(model);
    let rows = catalog::load_merged(&setup.agent_dir)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let row =
        catalog::find_in_rows(&rows, id).map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    Ok((row, level))
}

/// Refuses a thinking level that is not one of the seven names or that the model does not
/// support: when the row names a `thinkingLevelMap` the level must be listed in it, otherwise
/// the catalog's default ladder decides ([`catalog::supported_levels`]), and the refusal lists those levels.
pub(crate) fn check_thinking(row: &ModelRow, level: &str) -> Result<(), Refusal> {
    let parsed =
        serde_json::from_value::<ThinkingLevel>(Value::String(level.to_owned())).map_err(|_| {
            Refusal::Invalid(format!("unknown thinking level `{level}`"))
        })?;
    let supported = catalog::supported_levels(row);
    if supported.contains(&parsed) {
        Ok(())
    } else {
        let names: Vec<&str> = supported.iter().map(|level| level.name()).collect();
        Err(Refusal::Invalid(format!(
            "{}/{} does not support thinking level `{level}`; it has: {}",
            row.model.provider,
            row.model.id,
            names.join(", ")
        )))
    }
}

/// Refuses a role the runtime loader skips once `extends` folds, such as one whose base seat is
/// missing: a copy of it would not load either, so nothing is written.
pub(crate) fn refuse_unloadable(role: &str, trust_override: Option<bool>) -> Result<(), Refusal> {
    match frank_commands::role_show::folded_skip_reason(role, trust_override)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?
    {
        Some(reason) => Err(Refusal::Invalid(reason)),
        None => Ok(()),
    }
}

/// The loader problems `frank role show` reports for `role`. A role that does not exist is refused.
pub(crate) fn role_problems(role: &str, trust_override: Option<bool>) -> Result<Vec<String>, Refusal> {
    let report = frank_commands::role_show::json_quiet(role, false, trust_override)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let value: Value =
        serde_json::from_str(&report).map_err(|error| Refusal::Invalid(error.to_string()))?;
    Ok(value["problems"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|problem| problem.as_str().map(str::to_owned))
        .collect())
}

/// The `(table, role, value)` rows `frank role set <role> <model>` writes: the `modelRoles` row with
/// the bare catalog id, and a `thinkingLevelsByRole` row when `model` carries an `@level`.
pub(crate) fn model_rows(role: &str, model: &str) -> Vec<TableRow> {
    let (id, level) = frank_settings::task_reviewers::split_model_level(model);
    let mut rows = vec![("modelRoles", role.to_owned(), id.to_owned())];
    if let Some(level) = level {
        rows.push(("thinkingLevelsByRole", role.to_owned(), level.name().to_owned()));
    }
    rows
}

/// The value settings table `table` holds for `role` now: the `old` text of a change.
fn live_row(setup: &Setup, table: &str, role: &str) -> Option<String> {
    let settings = &setup.loaded.settings;
    let map = match table {
        "thinkingLevelsByRole" => &settings.thinking_levels_by_role,
        _ => &settings.model_roles,
    };
    map.get(role).cloned()
}

/// One edit per layer file that holds the rows. `file` names the layer for every row; `None` takes the
/// layer each row already lives in, so a row is written to the file the loader reads it from.
pub(crate) fn row_edits(
    setup: &Setup,
    rows: &[TableRow],
    file: Option<&Path>,
) -> Result<Vec<FileEdit>, Refusal> {
    let mut by_file: BTreeMap<PathBuf, Vec<TableRow>> = BTreeMap::new();
    for (table, role, value) in rows {
        let target = match file {
            Some(file) => file.to_path_buf(),
            None => layer_file(setup, &format!("{table}.{role}")).map_err(Refusal::Invalid)?,
        };
        by_file
            .entry(target)
            .or_default()
            .push((*table, role.clone(), value.clone()));
    }
    Ok(by_file
        .into_iter()
        .map(|(file, file_rows)| {
            let changes = file_rows
                .iter()
                .map(|(table, role, value)| Change {
                    file: file.clone(),
                    key: format!("{table}.{role}"),
                    old: live_row(setup, table, role).unwrap_or_else(|| "(unset)".to_owned()),
                    new: value.clone(),
                })
                .collect();
            let who = frank_settings::who_here("terminal");
            let apply: Apply = Box::new(move |path: &Path| {
                file_rows.iter().try_for_each(|(table, role, value)| {
                    save_table_row_by(path, table, role, Some(value.as_str()), &who)
                        .map_err(|error| format!("{error:#}"))
                })
            });
            FileEdit { file, changes, apply }
        })
        .collect())
}

/// Refuses a key that a profile or the `--config` overlay sets: a layer-file write would change nothing.
pub(crate) fn refuse_overridden_key(setup: &Setup, key: &str) -> Result<(), Refusal> {
    match setup.loaded.origin(key) {
        Some(Origin::Profile(profile)) => Err(Refusal::Invalid(format!(
            "{key} is set by profile {profile}; this command writes layer files, so edit that profile instead"
        ))),
        Some(Origin::Overlay) => Err(Refusal::Invalid(format!(
            "{key} is set by the --config overlay of this run; this command cannot change it"
        ))),
        Some(Origin::File(_)) | None => Ok(()),
    }
}

/// Refuses a row that a profile or the `--config` overlay sets: a layer-file write would change nothing.
pub(crate) fn refuse_overridden_rows(setup: &Setup, rows: &[(String, String)]) -> Result<(), Refusal> {
    rows.iter()
        .try_for_each(|(role, _)| refuse_overridden_key(setup, &format!("modelRoles.{role}")))
}

/// The `after` text of an entry no catalog row lines up with: the write is refused and nothing is written.
const NO_MATCH: &str = "no match";

/// The `after` text of an entry a list drops, because the move made it repeat an earlier entry.
const DROPPED: &str = "(dropped)";

/// The `after` text of an entry `provider off` leaves in place, because no replacement names a model for it.
const LEFT: &str = "(left)";

/// How a key holds its models: one text (`Scalar`), or a list of them (`List`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Scalar,
    List,
}

/// The settings keys that name a model, as dotted patterns in which a `*` stands for one table row
/// name. `replace` rewrites each one in every layer file that sets it. It writes a model as `provider/id`,
/// so a key belongs here only when the code that reads it takes that form.
const MODEL_KEYS: &[(&str, Shape)] = &[
    ("modelRoles.*", Shape::Scalar),
    ("compaction.summaryModel", Shape::Scalar),
    ("compaction.laneSummaryModel", Shape::Scalar),
    ("task.panels.*", Shape::List),
    ("task.presets.*.model", Shape::Scalar),
    ("task.presets.*.panel", Shape::List),
    ("modelSets.*.*", Shape::Scalar),
    ("task.stepDown.*", Shape::Scalar),
    ("task.cheapReviewers", Shape::List),
    ("defaultModel", Shape::Scalar),
    ("decision.model", Shape::Scalar),
    ("decision.principlesModel", Shape::Scalar),
    ("judge.checkModel", Shape::Scalar),
    ("memory.model", Shape::Scalar),
    ("plan.costModel", Shape::Scalar),
    ("prewalk.model", Shape::Scalar),
    ("find.judgeModel", Shape::Scalar),
    ("webSearch.model", Shape::Scalar),
    ("webSearch.model", Shape::List),
    ("proxy.upstream", Shape::Scalar),
    ("doctor.probeModels", Shape::List),
];

/// The keys of a role.toml that hold models: its `model`, and the `fallback_chain` after it.
const ROLE_KEYS: &[(&str, Shape)] = &[("model", Shape::Scalar), ("fallback_chain", Shape::List)];

/// The provider key a provider move rewrites too.
const PROVIDER_KEY: &str = "defaultProvider";

/// An entry split into its text and its `@level` suffix. A leading `@` names an alias and is never a
/// level, and a `@` that does not lead to a thinking level stays in the text.
fn split_level(entry: &str) -> (&str, Option<&str>) {
    match entry.rsplit_once('@') {
        Some((base, level)) if !base.is_empty() && ThinkingLevel::from_name(level).is_some() => {
            (base, Some(level))
        }
        _ => (entry, None),
    }
}

/// What `replace` writes for an entry that names OLD: a model's `provider/id`, however NEW was typed, or an
/// `@alias`. An alias takes the place of a selector entry, while a model id entry, and every `modelRoles`
/// row, takes the `provider/id` the alias's row names in the layer the entry is in ([`Matcher::new_text`]).
enum New {
    Model { key: String },
    Alias { name: String },
}

/// What OLD is. An `@alias` is matched by its spelling. A model id is matched by its spelling or by the
/// catalog row it names. A provider moves each row it holds to the same model under NEW. Only an `@alias`
/// OLD rewrites `@alias` entries: for the other two the alias's own `modelRoles` row moves, and the
/// entries that name the alias follow it.
enum Form {
    Alias { old: String, new: New },
    Model { old: String, row: Option<ModelRow>, new: New },
    Provider { old: String, new: String },
    /// `provider off NAME`: every entry that names NAME takes its replacement (see [`Off`]).
    Off(Off),
}

/// What `provider off NAME` moves each entry to: the same model at the `--to` provider, or without `--to` at a
/// provider that is on with a login, then `fallback`.
struct Off {
    provider: String,
    to: Option<To>,
    /// With `--to`, that model or a model of that provider. Without it, the `defaultModel` when it is on with a login,
    /// else the first model the settings already name whose provider is on with a login, else the credentialed
    /// default, else the first catalog row of an on provider with a login.
    fallback: Option<String>,
    /// The providers switched on once NAME is off.
    on: BTreeSet<String>,
    /// The providers in `on` that have a login. A keyless provider has one only when a place names it.
    on_login: BTreeSet<String>,
}

/// `--to` of `provider off`: a model every entry takes, or a provider whose same model an entry takes.
enum To {
    Model(String),
    Provider(String),
}

/// What one entry comes to: left as it is, moved to a new text, or named by no catalog row.
enum Mapped {
    Same,
    Moved(String),
    Unmatched,
    /// `provider off` finds no replacement, so the entry stays.
    Left,
}

/// One entry a rewritten key keeps: the text it is written as, that text with its model as `provider/id`
/// ([`Matcher::qualified`]), and whether the move changed it.
struct Kept {
    text: String,
    full: String,
    changed: bool,
}

/// One key's entries after the move: the list it becomes, the rows it changes as (before, after), and
/// whether a list dropped an entry.
struct Rewrite {
    entries: Vec<String>,
    rows: Vec<(String, String)>,
    dropped: bool,
    /// The entries as the key held them before the move.
    before: Vec<String>,
}

/// The OLD and NEW of one `replace`, resolved against the merged catalog.
struct Matcher {
    form: Form,
    rows: Vec<ModelRow>,
    /// The chains `accounts.toml` holds, by name.
    chains: BTreeMap<String, ChainConfig>,
    /// Every model the scan visits, in scan order, as (provider, `provider/id`). `provider off` reads it to learn
    /// which providers the settings name.
    seen: RefCell<Vec<(String, String)>>,
}

/// The settings one layer file's names resolve with: its view, and the provider a bare id in the key
/// resolves under (`None` where the key looks the bare id up unqualified).
#[derive(Clone, Copy)]
struct Names<'a> {
    view: &'a Settings,
    under: Option<&'a str>,
}

/// The settings view a file's names resolve with: a trusted project's file uses the project's merged view,
/// and every other file (a settings layer, or a role or agent of the agent directory) uses the global
/// settings alone.
fn view_of(setup: &Setup, project: bool) -> &Settings {
    if project {
        &setup.loaded.settings
    } else {
        &setup.global_only.settings
    }
}

impl Matcher {
    /// The catalog row a model id names, or `None` when none is unique. `under` is the provider a bare id
    /// resolves under, as the runtime resolves it (chat.rs `find_model`): a bare id is looked up as
    /// `provider/id`, and an id that already has a `/` is looked up as given.
    fn row_of(&self, id: &str, under: Option<&str>) -> Option<ModelRow> {
        row_under(&self.rows, id, under)
    }

    /// `entry` with its model as `provider/id` and its `@level` kept. An entry that names no catalog row,
    /// such as an `@alias`, comes back as it is.
    fn qualified(&self, entry: &str, under: Option<&str>) -> String {
        let (base, level) = split_level(entry);
        let Some(row) = self.row_of(base, under) else {
            return entry.to_owned();
        };
        let key = row.model.key();
        match level {
            Some(level) => format!("{key}@{level}"),
            None => key.to_string(),
        }
    }

    /// NEW as an entry of one file writes it. An alias selector takes the alias itself. Any other entry takes
    /// a model's `provider/id`: NEW's own, or that of the model the alias's `modelRoles` row names in `view`.
    fn new_text(&self, new: &New, as_selector: bool, view: &Settings) -> Result<String, Refusal> {
        Ok(match new {
            New::Model { key } => key.clone(),
            New::Alias { name } if as_selector => name.clone(),
            New::Alias { name } => alias_model(view, &self.rows, name)?.model.key().to_string(),
        })
    }

    fn map_entry(
        &self,
        entry: &str,
        in_model_roles: bool,
        names: Names<'_>,
    ) -> Result<Mapped, Refusal> {
        let (base, level) = split_level(entry);
        let suffix = level.map(|level| format!("@{level}")).unwrap_or_default();
        match &self.form {
            Form::Alias { old, new } => {
                if base != old.as_str() {
                    return Ok(Mapped::Same);
                }
                let text = self.new_text(new, !in_model_roles, names.view)?;
                Ok(Mapped::Moved(format!("{text}{suffix}")))
            }
            Form::Model { .. } | Form::Provider { .. } if base.starts_with('@') => Ok(Mapped::Same),
            Form::Model { old, row, new } => {
                let names_old = base == old.as_str()
                    || match (row, self.row_of(base, names.under)) {
                        (Some(old_row), Some(found)) => same_row(old_row, &found),
                        _ => false,
                    };
                if !names_old {
                    return Ok(Mapped::Same);
                }
                let text = self.new_text(new, false, names.view)?;
                Ok(Mapped::Moved(format!("{text}{suffix}")))
            }
            Form::Off(off) => {
                if base.starts_with('@') || !self.names_off(base, off, names.under) {
                    return Ok(Mapped::Same);
                }
                Ok(match self.off_target(off, base, names.under) {
                    Some(text) => Mapped::Moved(format!("{text}{suffix}")),
                    None => Mapped::Left,
                })
            }
            Form::Provider { old, new } => {
                let row = self.row_of(base, names.under);
                let prefixed = base
                    .strip_prefix(old.as_str())
                    .is_some_and(|rest| rest.starts_with('/'));
                let at_old = match &row {
                    Some(found) => found.model.provider == *old,
                    None => prefixed,
                };
                if !at_old {
                    return Ok(Mapped::Same);
                }
                let Some(found) = row else {
                    return Ok(Mapped::Unmatched);
                };
                let mut targets = self.rows.iter().filter(|candidate| {
                    candidate.model.provider == *new && catalog::same_model(&found, candidate)
                });
                Ok(match (targets.next(), targets.next()) {
                    (Some(target), None) => {
                        Mapped::Moved(format!("{new}/{}{suffix}", target.model.id))
                    }
                    _ => Mapped::Unmatched,
                })
            }
        }
    }

    /// Whether `base` (an entry without its level) names the provider `off` turns off.
    fn names_off(&self, base: &str, off: &Off, under: Option<&str>) -> bool {
        match self.row_of(base, under) {
            Some(row) => row.model.provider == off.provider,
            None => base
                .strip_prefix(off.provider.as_str())
                .is_some_and(|rest| rest.starts_with('/')),
        }
    }

    /// The provider an entry resolves to, `None` when it names no catalog row.
    fn provider_of(&self, entry: &str, names: Names<'_>) -> Option<String> {
        let (base, _) = split_level(entry);
        if base.starts_with('@') {
            return alias_model(names.view, &self.rows, base)
                .ok()
                .map(|row| row.model.provider);
        }
        self.row_of(base, names.under).map(|row| row.model.provider)
    }

    /// Whether an entry is usable once `off` turns its provider off: it names a provider that stays on.
    fn usable(&self, entry: &str, off: &Off, names: Names<'_>) -> bool {
        self.provider_of(entry, names)
            .is_some_and(|provider| provider != off.provider && off.on.contains(&provider))
    }

    /// The text an entry that names NAME takes under `provider off`: the `--to` model, else the same model at the
    /// `--to` provider, or without `--to` at a provider that is on with a login, else the fallback. `None` when none
    /// of them gives one.
    fn off_target(&self, off: &Off, base: &str, under: Option<&str>) -> Option<String> {
        let same = |allowed: &dyn Fn(&str) -> bool| {
            self.row_of(base, under)
                .and_then(|row| same_at(&self.rows, &row, allowed))
        };
        match &off.to {
            Some(To::Model(key)) => return Some(key.clone()),
            Some(To::Provider(provider)) => same(&|candidate| candidate == provider.as_str()),
            None => same(&|candidate| {
                candidate != off.provider.as_str() && off.on_login.contains(candidate)
            }),
        }
        .or_else(|| off.fallback.clone())
    }

    /// One key's entries after the move. A list drops a later entry that the move makes repeat an
    /// earlier one, when either of the two was moved. The earlier one is then written as `provider/id`.
    fn rewrite(
        &self,
        entries: &[String],
        in_model_roles: bool,
        list: bool,
        names: Names<'_>,
    ) -> Result<Rewrite, Refusal> {
        // An entry `--to` names a target for is moved there, never dropped for another usable entry.
        let usable = match &self.form {
            Form::Off(off) if list && off.to.is_none() => {
                entries.iter().any(|entry| self.usable(entry, off, names))
            }
            _ => false,
        };
        let mut kept: Vec<Kept> = Vec::new();
        let mut rows = Vec::new();
        let mut dropped = false;
        let mut moved: Vec<String> = Vec::new();
        for entry in entries {
            if let Some(row) = self.row_of(split_level(entry).0, names.under) {
                self.seen
                    .borrow_mut()
                    .push((row.model.provider.clone(), row.model.key().to_string()));
            }
            // `provider off` drops an entry of a list that has another usable entry.
            if let Form::Off(off) = &self.form
                && usable
                && self.names_off(split_level(entry).0, off, names.under)
            {
                rows.push((entry.clone(), DROPPED.to_owned()));
                dropped = true;
                continue;
            }
            let (post, changed) = match self.map_entry(entry, in_model_roles, names)? {
                Mapped::Same => (entry.clone(), false),
                Mapped::Moved(text) => {
                    let changed = text != *entry;
                    (text, changed)
                }
                Mapped::Unmatched | Mapped::Left => {
                    let note = if matches!(self.form, Form::Off(_)) {
                        LEFT
                    } else {
                        NO_MATCH
                    };
                    rows.push((entry.clone(), note.to_owned()));
                    kept.push(Kept {
                        text: entry.clone(),
                        full: entry.clone(),
                        changed: false,
                    });
                    continue;
                }
            };
            // The panel validator compares entries without their `@level` (task_reviewers.rs check_panels), so
            // entries that differ only in level repeat each other. So do a bare id and the same model's
            // `provider/id`: NEW is written in full, and a list can already hold it bare.
            let full = self.qualified(&post, names.under);
            let base = split_level(&full).0.to_owned();
            if changed {
                moved.push(base.clone());
            }
            // A repeat of a moved model is dropped too, bare or `provider/id`, even when neither entry moved itself.
            let repeated = kept.iter().position(|earlier| {
                list
                    && (changed || earlier.changed || moved.contains(&base))
                    && split_level(&earlier.full).0 == base
            });
            if let Some(at) = repeated {
                let earlier = &mut kept[at];
                if earlier.text != earlier.full {
                    rows.push((earlier.text.clone(), earlier.full.clone()));
                    earlier.text.clone_from(&earlier.full);
                    earlier.changed = true;
                }
                // The list could already hold the model twice, as `b` and `beta/b`. Written in full the two are the
                // same, so only the first stays.
                let (repeats, others): (Vec<Kept>, Vec<Kept>) = kept
                    .split_off(at + 1)
                    .into_iter()
                    .partition(|later| split_level(&later.full).0 == base);
                kept.extend(others);
                rows.extend(repeats.into_iter().map(|later| (later.text, DROPPED.to_owned())));
                dropped = true;
                rows.push((entry.clone(), DROPPED.to_owned()));
                continue;
            }
            if changed {
                rows.push((entry.clone(), post.clone()));
            }
            kept.push(Kept {
                text: post,
                full,
                changed,
            });
        }
        Ok(Rewrite {
            entries: kept.into_iter().map(|entry| entry.text).collect(),
            rows,
            dropped,
            before: entries.to_vec(),
        })
    }
}

/// Whether two catalog rows are the same model under the same provider.
fn same_row(a: &ModelRow, b: &ModelRow) -> bool {
    a.model.provider == b.model.provider && a.model.id == b.model.id
}

/// The catalog row an `@alias` names in `view`. A `modelRoles` row that holds no catalog row is refused.
fn alias_model(view: &Settings, rows: &[ModelRow], alias: &str) -> Result<ModelRow, Refusal> {
    let name = alias.strip_prefix('@').unwrap_or(alias);
    let value = view
        .model_roles
        .get(name)
        .ok_or_else(|| Refusal::Invalid(format!("`{alias}` names no modelRoles row")))?;
    let (id, _) = split_level(value);
    catalog::find_in_rows(rows, id).map_err(|error| Refusal::Invalid(format!("{error:#}")))
}

/// What NEW is for `replace`: an `@alias` must name a row whose model is in the catalog, and a model id
/// must be a catalog row written without an `@level` suffix.
fn new_target(setup: &Setup, rows: &[ModelRow], new: &str) -> Result<New, Refusal> {
    if new.starts_with('@') {
        if split_level(new).1.is_some() {
            return Err(Refusal::Input(format!(
                "`{new}` carries an `@level` suffix; pass the alias without one"
            )));
        }
        // Checked in the merged view, so an alias that no layer's `modelRoles` names is refused before any
        // file is read. Each file resolves the alias again in its own view when it writes it.
        alias_model(&setup.loaded.settings, rows, new)?;
        return Ok(New::Alias {
            name: new.to_owned(),
        });
    }
    let row = catalog_row(setup, new)?;
    // The runtime resolves a seat or modelRoles model by its exact text, and catalog ids hold no `@`
    // (task_reviewers.rs:8), so a NEW with an `@level` suffix would be written and then skipped.
    if frank_settings::task_reviewers::split_model_level(new).1.is_some() {
        return Err(Refusal::Input(format!(
            "`{new}` carries an `@level` suffix, which a seat or modelRoles row does not resolve; pass the bare model id"
        )));
    }
    Ok(New::Model {
        key: row.model.key().to_string(),
    })
}

/// `frank model replace OLD NEW`: each entry that names OLD takes NEW in every settings layer file that
/// sets it, and in every seat file and role.toml that holds it. OLD and NEW are each a model id, an
/// `@alias` or a provider. Returns the rows it changes. When no catalog row lines up with an entry it is
/// refused with the whole table, where that entry is a `NO_MATCH` row, and nothing is written.
pub(crate) fn replace(
    setup: &Setup,
    old: &str,
    new: &str,
    opts: Opts,
    trust_override: Option<bool>,
) -> Result<Outcome, Refusal> {
    if old == new {
        return Err(Refusal::Input(format!(
            "`{old}` is already `{new}`: nothing to replace"
        )));
    }
    let rows = catalog::load_merged(&setup.agent_dir)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let provider_move = !old.starts_with('@')
        && catalog::find_in_rows(&rows, old).is_err()
        && rows.iter().any(|row| row.model.provider == old);
    let form = if provider_move {
        if new.starts_with('@') || !rows.iter().any(|row| row.model.provider == new) {
            return Err(Refusal::Input(format!(
                "`{old}` is a provider, so `{new}` must be a provider too"
            )));
        }
        Form::Provider {
            old: old.to_owned(),
            new: new.to_owned(),
        }
    } else if old.starts_with('@') {
        Form::Alias {
            old: old.to_owned(),
            new: new_target(setup, &rows, new)?,
        }
    } else {
        Form::Model {
            old: old.to_owned(),
            row: catalog::find_in_rows(&rows, old).ok(),
            new: new_target(setup, &rows, new)?,
        }
    };
    // An accounts.toml that does not load has no chains to move, and the settings and role files still move.
    let (chains, warning) = match read_chains(setup) {
        Ok(chains) => (chains, None),
        Err(error) => (
            BTreeMap::new(),
            Some(format!("the fallback chains were not read, so none was changed: {error}")),
        ),
    };
    let matcher = Matcher {
        form,
        rows,
        chains,
        seen: RefCell::new(Vec::new()),
    };
    let missing = format!("no setting or role file has an entry for {old} to change");
    let mut outcome = rewrite_files(setup, &matcher, Some(missing.as_str()), opts, trust_override)?;
    outcome.warnings.extend(warning);
    if !opts.dry_run {
        let names = Names {
            view: &setup.loaded.settings,
            under: None,
        };
        outcome.lane_moves = move_lanes(
            trust_override,
            &|row: &LaneRow| {
                let model = row.model.as_deref()?;
                match matcher.map_entry(model, false, names) {
                    Ok(Mapped::Moved(text)) if text != model => Some(text),
                    _ => None,
                }
            },
            None,
        );
    }
    Ok(outcome)
}

/// The scan and the write of one `Matcher`, which `model replace` and `provider off` both run. `missing` is the
/// refusal for a scan that finds no entry: `replace` gives it, and `off` does not.
fn rewrite_files(
    setup: &Setup,
    matcher: &Matcher,
    missing: Option<&str>,
    opts: Opts,
    trust_override: Option<bool>,
) -> Result<Outcome, Refusal> {
    let who = frank_settings::who_here("terminal");
    let mut edits: Vec<FileEdit> = Vec::new();
    let mut out_rows: Vec<Row> = Vec::new();
    let mut roles: BTreeSet<String> = BTreeSet::new();
    let mut key_changes: Vec<KeyChange> = Vec::new();
    let project_file = match setup.loaded.project_origin() {
        Some(Origin::File(path)) => Some(path),
        _ => None,
    };
    for file in setup.loaded.layer_files() {
        let text = read_file(&file)?;
        let table = frank_settings::parse_table(&file, &text)
            .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
        let view = view_of(setup, project_file == Some(&file));
        let names = Names {
            view,
            under: view.default_provider.as_deref(),
        };
        let mut work = FileWork::new(file.clone(), false, matches!(matcher.form, Form::Off(_)));
        for &(pattern, shape) in MODEL_KEYS {
            // Only `defaultModel` resolves its bare id under `defaultProvider` (chat.rs `default_model_opt`);
            // every other settings key looks the bare id up unqualified.
            let under = if pattern == "defaultModel" {
                names.under
            } else {
                None
            };
            let names = Names { under, ..names };
            scan_keys(
                setup,
                &matcher,
                &table,
                (pattern, shape),
                "-",
                names,
                &mut work,
            )?;
        }
        // A provider move, or `provider off`, also moves `defaultProvider` to the provider of its replacement.
        let provider_move = match &matcher.form {
            Form::Provider { old, new } => Some((old.clone(), new.clone())),
            Form::Off(off) => off
                .fallback
                .as_deref()
                .and_then(|key| key.split_once('/'))
                .map(|(provider, _)| (off.provider.clone(), provider.to_owned())),
            _ => None,
        };
        if let Some((old, new)) = provider_move
            && let Some(toml::Value::String(provider)) = table.get(PROVIDER_KEY)
            && *provider == old
        {
            let rewrite = Rewrite {
                entries: vec![new.clone()],
                rows: vec![(old.clone(), new.clone())],
                dropped: false,
                before: vec![old.clone()],
            };
            work.add(
                setup,
                vec![PROVIDER_KEY.to_owned()],
                PROVIDER_KEY,
                "-",
                Shape::Scalar,
                &rewrite,
            )?;
        }
        let FileWork {
            sets,
            changes,
            rows: file_rows,
            roles: file_roles,
            keys: file_keys,
            ..
        } = work;
        out_rows.extend(file_rows);
        roles.extend(file_roles);
        key_changes.extend(file_keys);
        if !sets.is_empty() {
            edits.push(settings_edit(file, changes, sets, who.clone()));
        }
    }
    let seats = seat_files(setup);
    let role_files = role_toml_files(setup);
    let mut known: BTreeSet<String> = seats.keys().cloned().collect();
    known.extend(role_files.iter().map(|(name, _, _)| name.clone()));
    for (seat, candidates) in &seats {
        for (file, project) in candidates {
            let text = read_file(file)?;
            let entries = seat_file::read_models(&text)
                .map_err(|error| Refusal::Invalid(format!("{}: {error}", file.display())))?;
            let view = view_of(setup, *project);
            let names = Names {
                view,
                under: view.default_provider.as_deref(),
            };
            let rewrite = matcher.rewrite(&entries, false, true, names)?;
            let mut work = FileWork::new(file.clone(), true, false);
            work.add(
                setup,
                vec!["model".to_owned()],
                "model",
                seat,
                Shape::List,
                &rewrite,
            )?;
            if work.sets.is_empty() {
                out_rows.extend(work.rows);
                continue;
            }
            let pairs: Vec<(String, String)> = rewrite
                .rows
                .iter()
                .filter(|(_, after)| {
                    after.as_str() != DROPPED && after.as_str() != NO_MATCH && after.as_str() != LEFT
                })
                .cloned()
                .collect();
            let items = rewrite.dropped.then(|| rewrite.entries.clone());
            let apply: Apply = Box::new(move |path: &Path| {
                let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
                let next = match &items {
                    Some(entries) => seat_file::set_list(&text, "model", entries)?,
                    None => {
                        let mut next = text;
                        for (before, after) in &pairs {
                            next = seat_file::replace_model(&next, before, after)?;
                        }
                        next
                    }
                };
                seat_file::write_seat(path, &next)
            });
            out_rows.extend(work.rows);
            roles.extend(work.roles);
            key_changes.extend(work.keys);
            edits.push(FileEdit {
                file: file.clone(),
                changes: work.changes,
                apply,
            });
        }
    }
    for (seat, file, project) in &role_files {
        let text = read_file(file)?;
        let table: toml::Table = toml::from_str(&text)
            .map_err(|error| Refusal::Invalid(format!("{}: {error}", file.display())))?;
        let view = view_of(setup, *project);
        let names = Names {
            view,
            under: view.default_provider.as_deref(),
        };
        let mut work = FileWork::new(file.clone(), true, false);
        for &(pattern, shape) in ROLE_KEYS {
            scan_keys(
                setup,
                &matcher,
                &table,
                (pattern, shape),
                seat,
                names,
                &mut work,
            )?;
        }
        let FileWork {
            sets,
            changes,
            rows: file_rows,
            roles: file_roles,
            keys: file_keys,
            ..
        } = work;
        out_rows.extend(file_rows);
        roles.extend(file_roles);
        key_changes.extend(file_keys);
        if !sets.is_empty() {
            edits.push(role_toml_edit(file.clone(), changes, sets));
        }
    }
    if !matcher.chains.is_empty() {
        let accounts_path = frank_archive::accounts::file_path(&setup.agent_dir)
            .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
        let names = Names {
            view: &setup.global_only.settings,
            under: None,
        };
        let mut work = FileWork::new(
            accounts_path.clone(),
            false,
            matches!(matcher.form, Form::Off(_)),
        );
        for (chain, config) in &matcher.chains {
            let mut rewrite = matcher.rewrite(&config.steps, false, true, names)?;
            // A step with no counterpart stays as it is and is shown as left, never refused.
            for (_, after) in &mut rewrite.rows {
                if after.as_str() == NO_MATCH {
                    *after = LEFT.to_owned();
                }
            }
            work.add(
                setup,
                vec!["chains".to_owned(), chain.clone(), "steps".to_owned()],
                &format!("chains.{chain}.steps"),
                "-",
                Shape::List,
                &rewrite,
            )?;
        }
        let FileWork {
            sets,
            changes,
            rows: file_rows,
            keys: file_keys,
            ..
        } = work;
        out_rows.extend(file_rows);
        key_changes.extend(file_keys);
        if !sets.is_empty() {
            edits.push(accounts_edit(accounts_path, changes, sets));
        }
    }
    if let Some(missing) = missing
        && out_rows.is_empty()
    {
        return Err(Refusal::Input(missing.to_owned()));
    }
    let unmatched: Vec<&str> = out_rows
        .iter()
        .filter(|row| row.after == NO_MATCH)
        .map(|row| row.before.as_str())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !unmatched.is_empty() {
        return Err(Refusal::Invalid(format!(
            "no catalog row lines up with {}; nothing was written\n{}",
            unmatched.join(", "),
            table(&out_rows).trim_end()
        )));
    }
    // Only `check_loads` after a real write reads these baselines, so a dry run loads no role.
    let mut checks: Vec<Check> = Vec::new();
    if !opts.dry_run {
        for role in roles.iter().filter(|role| known.contains(*role)) {
            let before = role_problems(role, trust_override)?;
            checks.push((role.clone(), before));
        }
    }
    let mut outcome = run(
        opts,
        Plan {
            edits,
            created_dir: None,
            warnings: Vec::new(),
        },
        &checks,
        trust_override,
    )?;
    outcome.rows = out_rows;
    outcome.keys = key_changes;
    Ok(outcome)
}

/// `frank provider off NAME [--to PROVIDER_OR_MODEL]`: moves each entry that names NAME to its replacement in the
/// settings layers, seat files, role files and accounts.toml chains, and moves the live lanes on NAME. The switch
/// and the record are `provider.rs`'s, written after this. A dry run writes nothing and moves no lane. With
/// `this_machine`, the machine that passed the command on judged the logins, so an entry with no replacement here is
/// left and NAME is still switched off.
pub(crate) fn off(
    setup: &Setup,
    name: &str,
    to: Option<&str>,
    this_machine: bool,
    opts: Opts,
    trust_override: Option<bool>,
) -> Result<Outcome, Refusal> {
    let rows = catalog::load_merged(&setup.agent_dir)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let providers = frank_ai::catalog::providers(&setup.agent_dir)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let auth_dir = frank_archive::accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    let accounts = frank_archive::accounts::load(&setup.agent_dir, auth_dir)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let accounts_path = frank_archive::accounts::file_path(&setup.agent_dir)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let now = frank_types::now_ms();
    let logins = login_providers(&rows, &accounts.file, &accounts_path, now)?;
    let known: BTreeSet<String> = rows
        .iter()
        .map(|row| row.model.provider.clone())
        .chain(providers.iter().map(|row| row.id.clone()))
        .collect();
    let disabled: Vec<String> = setup.global_only.settings.disabled_providers.clone();
    let mut disabled_after = disabled.clone();
    if !disabled_after.iter().any(|off| off == name) {
        disabled_after.push(name.to_owned());
    }
    let on: BTreeSet<String> = known
        .iter()
        .filter(|provider| !disabled_after.iter().any(|off| off == provider.as_str()))
        .cloned()
        .collect();
    // With `this_machine`, a `--to` this machine cannot take is a warning, and no entry gets another replacement.
    // A lane moved without `--to` follows its role, and the retiring provider is skipped; a `--to` move pins.
    let role_off = to.is_none().then_some(name);
    let (to, refused) = match to.map(|text| off_to(&rows, name, text, &on)).transpose() {
        Err(refusal) if this_machine => (None, Some(refusal.to_string())),
        to => (to?, None),
    };
    // The first pass reads every place that names a model and moves nothing. It shows which providers the settings
    // name, and the models they name, in scan order.
    let mut matcher = Matcher {
        form: Form::Off(Off {
            provider: name.to_owned(),
            to: None,
            fallback: None,
            on: BTreeSet::new(),
            on_login: BTreeSet::new(),
        }),
        rows,
        chains: accounts.file.chains.clone(),
        seen: RefCell::new(Vec::new()),
    };
    rewrite_files(setup, &matcher, None, Opts { dry_run: true, ..opts }, trust_override)?;
    let seen = matcher.seen.take();
    let mut configured: BTreeSet<String> = seen.iter().map(|(provider, _)| provider.clone()).collect();
    configured.extend(user_providers(&setup.agent_dir)?);
    let keyless = |provider: &str| {
        providers
            .iter()
            .any(|row| row.id == provider && row.auth == catalog::AuthKind::None)
    };
    let login = |provider: &str| {
        // A keyless provider has no credential to check, so it has a login only when a place names it.
        if keyless(provider) {
            return configured.contains(provider);
        }
        logins.contains(provider)
    };
    let switched_on = |provider: &str| !disabled.iter().any(|off| off == provider);
    let login_on: Vec<&String> = known
        .iter()
        .filter(|provider| switched_on(provider.as_str()) && login(provider.as_str()))
        .collect();
    if !this_machine && login_on.len() == 1 && login_on[0] == name {
        return Err(Refusal::Input(format!(
            "{name} is the only provider with a login that is switched on, so nothing was changed."
        )));
    }
    let on_login: BTreeSet<String> = on
        .iter()
        .filter(|provider| refused.is_none() && login(provider.as_str()))
        .cloned()
        .collect();
    let under = setup.loaded.settings.default_provider.as_deref();
    let default_row = setup
        .loaded
        .settings
        .default_model
        .as_deref()
        .and_then(|id| row_under(&matcher.rows, id, under));
    // The model already configured at a provider `allowed` takes: the default model, else the first the settings name.
    let configured_model = |allowed: &dyn Fn(&str) -> bool| {
        default_row
            .as_ref()
            .filter(|row| allowed(&row.model.provider))
            .map(|row| row.model.key().to_string())
            .or_else(|| {
                seen.iter()
                    .find(|(provider, _)| allowed(provider))
                    .map(|(_, key)| key.clone())
            })
    };
    let first_row = |allowed: &dyn Fn(&ModelRow) -> bool| {
        matcher
            .rows
            .iter()
            .find(|row| allowed(row))
            .map(|row| row.model.key().to_string())
    };
    // The replacement for an entry with no other. With `--to` it is that model, or a model of that provider: a
    // configured one, then the provider's own default, then its first catalog row. Without `--to` it is the first that
    // is on with a login: a configured model, then the credentialed default, then the first catalog row. A switched-off
    // provider is never a target.
    let fallback = match &to {
        Some(To::Model(key)) => Some(key.clone()),
        Some(To::Provider(id)) => {
            let default_model = providers
                .iter()
                .find(|row| row.id == *id)
                .and_then(|row| row.default_model.as_deref());
            configured_model(&|provider| provider == id.as_str())
                .or_else(|| {
                    first_row(&|row| {
                        row.model.provider == *id && default_model == Some(row.model.id.as_str())
                    })
                })
                .or_else(|| first_row(&|row| row.model.provider == *id))
        }
        // `credentialed_model` errors when `enabledProviders` leaves out a provider it would take, the state `off` may
        // be run in. That error does not stop `off`: the scan takes the first catalog row instead.
        None => configured_model(&|provider| on_login.contains(provider))
            .or_else(|| {
                setup
                    .credentialed_model(&accounts.file, &matcher.rows, &disabled_after)
                    .ok()
                    .flatten()
                    .filter(|row| on_login.contains(&row.model.provider))
                    .map(|row| row.model.key().to_string())
            })
            .or_else(|| first_row(&|row| on_login.contains(&row.model.provider))),
    };
    matcher.form = Form::Off(Off {
        provider: name.to_owned(),
        to,
        fallback,
        on,
        on_login,
    });
    let mut outcome = rewrite_files(setup, &matcher, None, opts, trust_override)?;
    outcome.warnings.extend(refused);
    if !opts.dry_run {
        let names = Names {
            view: &setup.loaded.settings,
            under: None,
        };
        outcome.lane_moves = move_lanes(trust_override, &|row: &LaneRow| {
            // A lane another machine runs is moved there, when the command runs on that machine.
            let sent = row.remote.as_ref().is_some_and(|remote| remote.lane.is_some());
            if sent || row.lane.contains('/') {
                return None;
            }
            // A model named for the lane (`--model`) keeps it: only a move that follows the role skips the lane.
            if role_off.is_some() && row.launch_model.is_some() {
                return None;
            }
            let model = row.model.as_deref()?;
            match matcher.map_entry(model, false, names) {
                Ok(Mapped::Moved(text)) if text != model => Some(text),
                _ => None,
            }
        }, role_off);
    }
    Ok(outcome)
}

/// The providers one of whose rows resolves a credential now, read as a route reads it: an account `route_step` gives
/// the row, or the row's own key (`api_key_for` with no account) when it gives none. A relayed row's key is on the
/// machine that holds it. It runs on its own runtime, as `frank_archive::accounts::own_login_provider_ids` does,
/// because the caller may already be inside one.
fn login_providers(
    rows: &[ModelRow],
    accounts: &AccountsFile,
    path: &Path,
    now: u64,
) -> Result<BTreeSet<String>, Refusal> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<BTreeSet<String>, String> {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| format!("{error:#}"))?;
                Ok(runtime.block_on(async {
                    let mut ids = BTreeSet::new();
                    // What did not resolve, so the rows that share a credential read it once.
                    let mut failed_accounts = Vec::new();
                    let mut failed_commands = Vec::new();
                    for row in rows {
                        let provider = &row.model.provider;
                        if ids.contains(provider) {
                            continue;
                        }
                        if row.relay.is_some() {
                            ids.insert(provider.clone());
                            continue;
                        }
                        let Ok(Some(step)) =
                            frank_ai::accounts::route_step(row, accounts, path, now)
                        else {
                            continue;
                        };
                        if step.accounts.is_empty() {
                            let command = (provider, &row.credential_command);
                            if failed_commands.contains(&command) {
                                continue;
                            }
                            if frank_ai::credentials::api_key_for(row, None).await.is_ok() {
                                ids.insert(provider.clone());
                            } else {
                                failed_commands.push(command);
                            }
                            continue;
                        }
                        for account in step.accounts {
                            if account.is_disabled_at(now) || failed_accounts.contains(&account) {
                                continue;
                            }
                            let resolves = match &account.credential {
                                // A login file that reads is enough: `api_key_for` would refresh a stale login
                                // over the network, and a dry run writes nothing.
                                AccountCredential::Oauth { store } => {
                                    frank_ai::oauth::store::read(store).is_ok()
                                }
                                _ => frank_ai::credentials::api_key_for(row, Some(&account))
                                    .await
                                    .is_ok(),
                            };
                            if resolves {
                                ids.insert(provider.clone());
                                break;
                            }
                            failed_accounts.push(account);
                        }
                    }
                    ids
                }))
            })
            .join()
            .map_err(|_| Refusal::Invalid("the login credential thread panicked".to_owned()))?
            .map_err(Refusal::Invalid)
    })
}

/// The providers a user's `models.toml` names: a `[[models]]` row's `provider` and a `[[providers]]` row's `id`. A
/// missing file names none.
fn user_providers(agent_dir: &Path) -> Result<BTreeSet<String>, Refusal> {
    let path = agent_dir.join(catalog::USER_MODELS_FILE);
    let text = read_or_empty(&path)?;
    let table: toml::Table = toml::from_str(&text)
        .map_err(|error| Refusal::Invalid(format!("{}: {error}", path.display())))?;
    let models = table
        .get("models")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row.get("provider"))
        .filter_map(toml::Value::as_str);
    let providers = table
        .get("providers")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row.get("id"))
        .filter_map(toml::Value::as_str);
    Ok(models.chain(providers).map(str::to_owned).collect())
}

/// The `--to` of `provider off`: a model (`provider/id`, or a bare id unique in the catalog), or a provider. It
/// must name a provider that stays switched on.
fn off_to(rows: &[ModelRow], name: &str, text: &str, on: &BTreeSet<String>) -> Result<To, Refusal> {
    let (provider, to) = match catalog::find_in_rows(rows, text) {
        Ok(row) => (row.model.provider.clone(), To::Model(row.model.key().to_string())),
        Err(_) if rows.iter().any(|row| row.model.provider == text) => {
            (text.to_owned(), To::Provider(text.to_owned()))
        }
        Err(error) => return Err(Refusal::Input(format!("{error:#}"))),
    };
    if provider == name {
        return Err(Refusal::Input(format!(
            "`--to {text}` names {name}, the provider that is turned off"
        )));
    }
    if !on.contains(&provider) {
        return Err(Refusal::Input(format!(
            "`--to {text}` names {provider}, which is not switched on"
        )));
    }
    Ok(to)
}

/// The catalog row a model id names under `under`, the provider a bare id resolves under. `None` looks the id up
/// as given.
fn row_under(rows: &[ModelRow], id: &str, under: Option<&str>) -> Option<ModelRow> {
    let found = match under {
        Some(provider) if !id.contains('/') => {
            catalog::find_in_rows(rows, &format!("{provider}/{id}"))
        }
        _ => catalog::find_in_rows(rows, id),
    };
    found.ok()
}

/// The `provider/id` of the one catalog row, at a provider `allowed` takes, that is the same model as `found`.
/// `None` when no such row, or more than one, exists.
fn same_at(rows: &[ModelRow], found: &ModelRow, allowed: impl Fn(&str) -> bool) -> Option<String> {
    let mut targets = rows.iter().filter(|candidate| {
        allowed(candidate.model.provider.as_str()) && catalog::same_model(found, candidate)
    });
    match (targets.next(), targets.next()) {
        (Some(target), None) => Some(target.model.key().to_string()),
        _ => None,
    }
}

/// A key's value as JSON: a string for a scalar key, a list for a list key.
fn json_of(shape: Shape, entries: &[String]) -> Value {
    match shape {
        Shape::Scalar => json!(entries.first().cloned().unwrap_or_default()),
        Shape::List => json!(entries),
    }
}

/// Moves the live lanes `pick` names. `model replace` and `provider off` are sync verbs, so this runs the lane
/// helper on the runtime that is already running.
fn move_lanes(
    trust_override: Option<bool>,
    pick: &dyn Fn(&LaneRow) -> Option<String>,
    role_off: Option<&str>,
) -> Vec<LaneMove> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(
            frank_lane_commands::lane_cmd::move_live_lanes(trust_override, pick, role_off),
        )
    })
}

/// The accounts.toml edit that sets each chain's `steps` in one save, keeping the rest of the file's text.
fn accounts_edit(
    file: PathBuf,
    changes: Vec<Change>,
    sets: Vec<(Vec<String>, toml::Value)>,
) -> FileEdit {
    let apply: Apply = Box::new(move |path: &Path| {
        let mut text = fs::read_to_string(path).map_err(|error| error.to_string())?;
        for (keys, value) in &sets {
            let segments: Vec<&str> = keys.iter().map(String::as_str).collect();
            text = frank_settings::set_text_value(&text, &segments, value)?;
        }
        seat_file::write_seat(path, &text)
    });
    FileEdit {
        file,
        changes,
        apply,
    }
}

/// The chains `accounts.toml` holds, by name. A missing file holds none.
fn read_chains(setup: &Setup) -> Result<BTreeMap<String, ChainConfig>, Refusal> {
    let path = frank_archive::accounts::file_path(&setup.agent_dir)
        .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let text = read_or_empty(&path)?;
    let file = frank_ai::accounts::parse(&text)
        .map_err(|error| Refusal::Invalid(format!("{}: {error:#}", path.display())))?;
    Ok(file.chains)
}

/// The rows one file's keys change under `replace` or `provider off`, and the writes that make them. A file is a
/// seat file when `seat` is set: its keys are the seat's, and a key is not checked against a profile. `soft` is set
/// by `provider off`, which leaves a key a profile sets as it is, where `replace` refuses.
struct FileWork {
    file: PathBuf,
    seat: bool,
    soft: bool,
    sets: Vec<(Vec<String>, toml::Value)>,
    changes: Vec<Change>,
    rows: Vec<Row>,
    roles: Vec<String>,
    keys: Vec<KeyChange>,
}

impl FileWork {
    fn new(file: PathBuf, seat: bool, soft: bool) -> Self {
        Self {
            file,
            seat,
            soft,
            sets: Vec::new(),
            changes: Vec::new(),
            rows: Vec::new(),
            roles: Vec::new(),
            keys: Vec::new(),
        }
    }

    /// Records one key's rewrite: its rows show under the file's place, and a changed key is written as
    /// the value its entries leave. A settings key a profile or the `--config` overlay sets is refused.
    fn add(
        &mut self,
        setup: &Setup,
        path: Vec<String>,
        place_key: &str,
        role: &str,
        shape: Shape,
        rewrite: &Rewrite,
    ) -> Result<(), Refusal> {
        if rewrite.rows.is_empty() {
            return Ok(());
        }
        let key = path.join(".");
        let mut changed = rewrite
            .rows
            .iter()
            .any(|(_, after)| after.as_str() != NO_MATCH && after.as_str() != LEFT);
        if changed
            && !self.seat
            && let Err(refusal) = refuse_overridden_key(setup, &key)
        {
            if !self.soft {
                return Err(refusal);
            }
            changed = false;
        }
        let place = format!(
            "{} {place_key}",
            frank_settings::settings_d::display_path(&setup.agent_dir, &self.file)
        );
        for (before, after) in &rewrite.rows {
            self.rows.push(Row {
                place: place.clone(),
                role: role.to_owned(),
                before: before.clone(),
                after: if changed {
                    after.clone()
                } else {
                    LEFT.to_owned()
                },
            });
        }
        if !changed {
            return Ok(());
        }
        if self.seat || place_key == "modelRoles" {
            self.roles.push(role.to_owned());
        }
        let value = match shape {
            Shape::Scalar => {
                toml::Value::String(rewrite.entries.first().cloned().unwrap_or_default())
            }
            Shape::List => toml::Value::Array(
                rewrite
                    .entries
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        };
        self.keys.push(KeyChange {
            file: self.file.clone(),
            path: path.clone(),
            before: json_of(shape, &rewrite.before),
            after: json_of(shape, &rewrite.entries),
        });
        self.changes.push(Change {
            file: self.file.clone(),
            key,
            old: rewrite
                .rows
                .iter()
                .map(|(before, _)| before.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            new: rewrite
                .rows
                .iter()
                .map(|(_, after)| after.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        });
        self.sets.push((path, value));
        Ok(())
    }
}

/// Rewrites each value the dotted `pattern` finds in `table` and records the changed ones in `work`. A
/// `*` names a role: the last one is the role a row shows under, and `default_role` shows when there is none.
/// `names` is the file's view and the provider its bare ids resolve under.
fn scan_keys(
    setup: &Setup,
    matcher: &Matcher,
    table: &toml::Table,
    (pattern, shape): (&str, Shape),
    default_role: &str,
    names: Names<'_>,
    work: &mut FileWork,
) -> Result<(), Refusal> {
    let segments: Vec<&str> = pattern.split('.').collect();
    let mut found: Vec<(Vec<String>, toml::Value)> = Vec::new();
    find_values(table, &segments, &mut Vec::new(), &mut found);
    for (path, value) in &found {
        let Some(entries) = entries_of(shape, value) else {
            continue;
        };
        let (place_key, role) = place_of(&segments, path, default_role);
        let rewrite = matcher.rewrite(
            &entries,
            place_key == "modelRoles",
            shape == Shape::List,
            names,
        )?;
        // A `proxy.upstream` that names a chain in accounts.toml, or would after the move, is not rewritten.
        if place_key == "proxy.upstream"
            && entries
                .iter()
                .chain(&rewrite.entries)
                .any(|text| matcher.chains.contains_key(text))
        {
            continue;
        }
        work.add(setup, path.clone(), &place_key, &role, shape, &rewrite)?;
    }
    Ok(())
}

/// Every value a dotted `segments` pattern finds under `node`, each with the path of keys that reached it.
fn find_values(
    node: &toml::Table,
    segments: &[&str],
    path: &mut Vec<String>,
    found: &mut Vec<(Vec<String>, toml::Value)>,
) {
    let Some((head, rest)) = segments.split_first() else {
        return;
    };
    let names: Vec<String> = if *head == "*" {
        node.keys().cloned().collect()
    } else {
        vec![(*head).to_owned()]
    };
    for name in names {
        let Some(child) = node.get(&name) else {
            continue;
        };
        path.push(name);
        if rest.is_empty() {
            found.push((path.clone(), child.clone()));
        } else if let Some(table) = child.as_table() {
            find_values(table, rest, path, found);
        }
        path.pop();
    }
}

/// The place a pattern's key shows as (its `*` names drop out, except the ones that name nothing) and the
/// role it names: the last `*`'s row name, or `default_role` when the pattern has no `*`.
fn place_of(segments: &[&str], path: &[String], default_role: &str) -> (String, String) {
    let last = segments.iter().rposition(|segment| *segment == "*");
    let mut place: Vec<String> = Vec::new();
    for (index, segment) in segments.iter().enumerate() {
        if *segment != "*" {
            place.push((*segment).to_owned());
        } else if Some(index) != last {
            place.push(path[index].clone());
        }
    }
    let role = last.map_or_else(|| default_role.to_owned(), |index| path[index].clone());
    (place.join("."), role)
}

/// The entries a key holds, or `None` when its value is not the shape the key takes. A list with a
/// non-string entry does not load, so it is left alone.
fn entries_of(shape: Shape, value: &toml::Value) -> Option<Vec<String>> {
    match (shape, value) {
        (Shape::Scalar, toml::Value::String(text)) => Some(vec![text.clone()]),
        (Shape::List, toml::Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => None,
    }
}

/// The layer-file edit that sets each key in `sets` (dotted, with the value it takes) in one save.
fn settings_edit(
    file: PathBuf,
    changes: Vec<Change>,
    sets: Vec<(Vec<String>, toml::Value)>,
    who: String,
) -> FileEdit {
    let apply: Apply = Box::new(move |path: &Path| {
        let mut edit = frank_settings::Edit::new();
        for (keys, value) in &sets {
            edit.set_segments(keys.clone(), value.clone());
        }
        frank_settings::save_scope_by(path, &edit, &who).map_err(|error| format!("{error:#}"))
    });
    FileEdit {
        file,
        changes,
        apply,
    }
}

/// The role.toml edit that sets each key in `sets` to its value, keeping the rest of the file's text.
fn role_toml_edit(
    file: PathBuf,
    changes: Vec<Change>,
    sets: Vec<(Vec<String>, toml::Value)>,
) -> FileEdit {
    let apply: Apply = Box::new(move |path: &Path| {
        let mut text = fs::read_to_string(path).map_err(|error| error.to_string())?;
        for (keys, value) in &sets {
            text = seat_file::set_role_key(&text, &keys.join("."), value)?;
        }
        seat_file::write_seat(path, &text)
    });
    FileEdit {
        file,
        changes,
        apply,
    }
}

/// Each `roles/<name>/role.toml` the loader may read, by folder name, with whether it is in a trusted
/// project (`true`) or in the agent directory (`false`).
fn role_toml_files(setup: &Setup) -> Vec<(String, PathBuf, bool)> {
    let roots = setup.role_roots();
    let mut files = Vec::new();
    for (base, project) in std::iter::once((&roots.agent_dir, false))
        .chain(roots.project.as_ref().map(|base| (base, true)))
    {
        let Ok(entries) = fs::read_dir(base.join(&roots.roles)) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if frank_lane_commands::lane_cmd::RETIRED_SEATS.contains(&name.as_str()) {
                continue;
            }
            let file = entry.path().join("role.toml");
            if file.is_file() {
                files.push((name, file, project));
            }
        }
    }
    files
}

/// A file's text, or the refusal that names it when it cannot be read.
fn read_file(path: &Path) -> Result<String, Refusal> {
    fs::read_to_string(path).map_err(|error| Refusal::Invalid(format!("{}: {error}", path.display())))
}

/// Each seat file the loader may read, by name: the flat `agents/*.md` files and the `roles/<name>/agent.md`
/// folders of the agent directory and of a trusted project. A name can have several files, because a folder
/// seat may extend a flat seat of the same name and the flat file then supplies its model chain. An
/// untrusted project is not read, as the loader does not read it.
/// Each file is tagged with whether it is in a trusted project (`true`) or the agent directory (`false`).
fn seat_files(setup: &Setup) -> BTreeMap<String, Vec<(PathBuf, bool)>> {
    let roots = setup.role_roots();
    let mut files = BTreeMap::new();
    for (base, project) in std::iter::once((&roots.agent_dir, false))
        .chain(roots.project.as_ref().map(|base| (base, true)))
    {
        flat_seat_files(&base.join(&roots.agents), project, &mut files);
        folder_seat_files(&base.join(&roots.roles), project, &mut files);
    }
    files
}

/// The flat `*.md` agent files directly under `dir`, sorted by path, each under its frontmatter `name`.
fn flat_seat_files(dir: &Path, project: bool, files: &mut BTreeMap<String, Vec<(PathBuf, bool)>>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md") && path.is_file())
        .collect();
    paths.sort();
    for path in paths {
        let name = fs::read_to_string(&path)
            .ok()
            .and_then(|text| seat_file::read_name(&text).ok());
        if let Some(name) = name {
            if frank_lane_commands::lane_cmd::RETIRED_SEATS.contains(&name.as_str()) {
                continue;
            }
            files.entry(name).or_default().push((path, project));
        }
    }
}

/// The `<name>/agent.md` role folders directly under `dir`, each under its folder name.
fn folder_seat_files(
    dir: &Path,
    project: bool,
    files: &mut BTreeMap<String, Vec<(PathBuf, bool)>>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if frank_lane_commands::lane_cmd::RETIRED_SEATS.contains(&name.as_str()) {
            continue;
        }
        let agent = entry.path().join("agent.md");
        if agent.is_file() {
            files.entry(name).or_default().push((agent, project));
        }
    }
}

/// The agent.md of role `role` in the agent directory's `roles` folder.
pub(crate) fn agent_file(setup: &Setup, role: &str) -> PathBuf {
    setup.agent_dir.join("roles").join(role).join("agent.md")
}

/// A file a plan creates: its text is written whole, and its change shows as added.
pub(crate) fn created_file(path: PathBuf, text: String) -> FileEdit {
    let key = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let changes = vec![Change {
        file: path.clone(),
        key,
        old: "(absent)".to_owned(),
        new: "(created)".to_owned(),
    }];
    let apply: Apply = Box::new(move |target: &Path| {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(target, &text).map_err(|error| error.to_string())
    });
    FileEdit {
        file: path,
        changes,
        apply,
    }
}

/// Applies the plan, then reloads each checked role. A failure restores every file the plan touched.
pub(crate) fn run(
    opts: Opts,
    plan: Plan,
    checks: &[Check],
    trust_override: Option<bool>,
) -> Result<Outcome, Refusal> {
    let changes: Vec<Change> = plan
        .edits
        .iter()
        .flat_map(|edit| edit.changes.iter().cloned())
        .collect();
    if opts.dry_run {
        sweep_dead_roots(SCRATCH_PREFIX);
        let mut diff = String::new();
        for (index, edit) in plan.edits.iter().enumerate() {
            let old = read_or_empty(&edit.file)?;
            let new = preview(index, edit)?;
            diff.push_str(&frank_config::model_verbs::diff(&edit.file, &old, &new));
        }
        return Ok(Outcome {
            changes,
            backup: None,
            warnings: plan.warnings,
            diff,
            rows: Vec::new(),
            backups: Vec::new(),
            keys: Vec::new(),
            lane_moves: Vec::new(),
        });
    }
    let setup = load_quiet(trust_override)?;
    frank_config::app::refuse_lane_live_write(
        frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV,
        &setup.app,
    )
    .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
    let mut done = Vec::new();
    let result = apply_all(&plan, &mut done)
        .and_then(|()| check_loads(checks, trust_override));
    if let Err(error) = result {
        return Err(match rollback(&plan, &done) {
            Ok(()) => error,
            Err(restore) => Refusal::Invalid(format!("{error}; restoring failed: {restore}")),
        });
    }
    let backup_pairs: Vec<(PathBuf, Option<PathBuf>)> = done
        .iter()
        .map(|entry| (entry.file.clone(), entry.backup.clone()))
        .collect();
    let mut warnings = plan.warnings;
    let mut backups = done.iter().filter_map(|entry| entry.backup.clone());
    let backup = backups.next();
    for extra in backups {
        warnings.push(format!("also backed up to {}", extra.display()));
    }
    Ok(Outcome {
        changes,
        backup,
        warnings,
        diff: String::new(),
        rows: Vec::new(),
        backups: backup_pairs,
        keys: Vec::new(),
        lane_moves: Vec::new(),
    })
}

/// Backs up and applies each edit in order. Each file is recorded before its edit runs, so a
/// failed edit still has its file restored.
fn apply_all(plan: &Plan, done: &mut Vec<Done>) -> Result<(), Refusal> {
    for edit in &plan.edits {
        let created = !edit.file.exists();
        let backup = model_row::backup(&edit.file).map_err(Refusal::Invalid)?;
        done.push(Done {
            file: edit.file.clone(),
            backup,
            created,
        });
        (edit.apply)(&edit.file).map_err(Refusal::Invalid)?;
    }
    Ok(())
}

fn check_loads(checks: &[Check], trust_override: Option<bool>) -> Result<(), Refusal> {
    for (role, before) in checks {
        let after = role_problems(role, trust_override)?;
        if let Some(problem) = after.iter().find(|problem| !before.contains(problem)) {
            return Err(Refusal::Invalid(format!(
                "role {role} does not load after the write: {problem}"
            )));
        }
    }
    Ok(())
}

fn rollback(plan: &Plan, done: &[Done]) -> Result<(), String> {
    for entry in done.iter().rev() {
        match (&entry.backup, entry.created) {
            (Some(backup), _) => {
                fs::copy(backup, &entry.file)
                    .map_err(|error| format!("{}: {error}", entry.file.display()))?;
            }
            // The edit failed before it wrote this file, so there is nothing to remove.
            (None, true) => match fs::remove_file(&entry.file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("{}: {error}", entry.file.display())),
            },
            (None, false) => {}
        }
    }
    if let Some(dir) = &plan.created_dir {
        fs::remove_dir_all(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    }
    Ok(())
}

/// A preview's scratch root in the temp folder is this prefix and the process id.
const SCRATCH_PREFIX: &str = "frank-role-preview-";

/// A killed preview never drops its [`ScratchRoot`], so the next one removes the roots of processes
/// that are gone. A folder that cannot be removed, another user's, stays.
fn sweep_dead_roots(prefix: &str) {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let pid = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(prefix))
            .and_then(|pid| pid.parse::<i32>().ok());
        if let Some(pid) = pid
            && pid > 0
            && !frank_proc::process_groups::process_exists(pid)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Removes the preview scratch root when dropped, so a preview leaves nothing behind on any return path.
struct ScratchRoot(PathBuf);

impl ScratchRoot {
    /// Makes `root`, private to the user. A `root` that already exists is refused and left alone:
    /// the temp folder is shared, and a folder somebody else made can hold symlinks to write through.
    fn create(root: &Path) -> std::io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(root)?;
        Ok(Self(root.to_path_buf()))
    }
}

impl Drop for ScratchRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The text `edit` would write, made on a scratch copy of its file so the real file is not touched.
/// The writers take a path (`save_scope`, `write_seat`), so the copy is a file.
fn preview(index: usize, edit: &FileEdit) -> Result<String, Refusal> {
    let root = std::env::temp_dir().join(format!("{SCRATCH_PREFIX}{}", std::process::id()));
    let _scratch = ScratchRoot::create(&root)
        .map_err(|error| Refusal::Invalid(format!("{}: {error}", root.display())))?;
    let dir = root.join(index.to_string());
    let name = edit
        .file
        .file_name()
        .ok_or_else(|| Refusal::Invalid(format!("{} has no file name", edit.file.display())))?;
    let scratch = dir.join(name);
    fs::create_dir(&dir).map_err(|error| Refusal::Invalid(error.to_string()))?;
    if edit.file.exists() {
        fs::copy(&edit.file, &scratch).map_err(|error| Refusal::Invalid(error.to_string()))?;
    }
    // A writer's refusal names the path it was given; the user knows the real file, not the copy.
    (edit.apply)(&scratch).map_err(|error| {
        let copy = scratch.display().to_string();
        Refusal::Invalid(error.replace(&copy, &edit.file.display().to_string()))
    })?;
    read_or_empty(&scratch)
}

fn read_or_empty(path: &Path) -> Result<String, Refusal> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(Refusal::Invalid(format!("{}: {error}", path.display()))),
    }
}

/// Prints the outcome: one line per change, then the diff under `--dry-run`, or the JSON object under `--json`.
/// An outcome with rows (`model replace`) prints them as one table in place of the change lines and the diff.
pub(crate) fn finish(opts: Opts, result: Result<Outcome, Refusal>) -> ExitCode {
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(refusal) => {
            if opts.json {
                println!(
                    "{}",
                    json!({"ok": false, "changed": [], "backup": null, "warnings": []})
                );
            }
            return report_refusal(&refusal);
        }
    };
    if opts.json {
        let changed: Vec<Value> = outcome
            .changes
            .iter()
            .map(|change| {
                json!({
                    "file": change.file.display().to_string(),
                    "key": change.key,
                    "old": change.old,
                    "new": change.new,
                })
            })
            .collect();
        println!(
            "{}",
            json!({
                "ok": true,
                "changed": changed,
                "backup": outcome.backup.as_ref().map(|path| path.display().to_string()),
                "warnings": outcome.warnings,
            })
        );
        return ExitCode::SUCCESS;
    }
    if outcome.rows.is_empty() {
        for change in &outcome.changes {
            println!(
                "{}: {} -> {} in {}",
                change.key,
                change.old,
                change.new,
                change.file.display()
            );
        }
        if opts.dry_run {
            print!("{}", outcome.diff);
        }
    } else {
        print!("{}", table(&outcome.rows));
    }
    for lane_move in &outcome.lane_moves {
        match &lane_move.error {
            None => println!(
                "moved {} {} -> {}",
                lane_move.lane, lane_move.from, lane_move.to
            ),
            Some(error) => eprintln!(
                "frank: lane {} not moved to {}: {error}",
                lane_move.lane, lane_move.to
            ),
        }
    }
    if let Some(backup) = &outcome.backup {
        println!("backup: {}", backup.display());
    }
    for warning in &outcome.warnings {
        println!("warning: {warning}");
    }
    ExitCode::SUCCESS
}

/// Prints a refusal to stderr and returns its exit code.
pub(crate) fn report_refusal(refusal: &Refusal) -> ExitCode {
    let _ = writeln!(std::io::stderr(), "frank: {refusal}");
    refusal.exit()
}

/// The rows as one table, `place  role  before  after`, each column padded to its widest cell.
fn table(rows: &[Row]) -> String {
    let mut cells: Vec<[&str; 4]> = vec![["place", "role", "before", "after"]];
    cells.extend(rows.iter().map(|row| {
        [
            row.place.as_str(),
            row.role.as_str(),
            row.before.as_str(),
            row.after.as_str(),
        ]
    }));
    let mut width = [0usize; 3];
    for cell in &cells {
        for (column, text) in cell.iter().take(3).enumerate() {
            width[column] = width[column].max(text.chars().count());
        }
    }
    let mut out = String::new();
    for cell in &cells {
        let _ = writeln!(
            out,
            "{:<a$}  {:<b$}  {:<c$}  {}",
            cell[0],
            cell[1],
            cell[2],
            cell[3],
            a = width[0],
            b = width[1],
            c = width[2]
        );
    }
    out
}

/// The `key: value` line of the front matter of `text`, or `None` when it has none.
pub(crate) fn front_matter_value(text: &str, key: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    let prefix = format!("{key}:");
    lines
        .take_while(|line| line.trim_end() != "---")
        .find_map(|line| line.strip_prefix(&prefix))
        .map(|value| value.trim().to_owned())
}

/// `text` with its last line set to `canary`, which the seat's prompt ends on.
pub(crate) fn with_canary(text: &str, canary: &str) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    if lines
        .last()
        .is_some_and(|line| line.trim_start().starts_with("SEAT-"))
    {
        lines.pop();
    }
    lines.push(canary);
    let mut out = lines.join("\n");
    out.push('\n');
    out
}
