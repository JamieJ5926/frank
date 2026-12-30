//! v2's model catalog and role rows as old Frank's Models tab reads them: the tab's own cache for
//! the catalog list and the roles view for one row per role. The request counts and the newest
//! prompt come from the document's usage window, and the token total from the model row itself. v2
//! records no latency, success rate or price, so every figure the tab derives from those stays
//! blank, and a value v2 does not know stays absent rather than zero. Each role row's model is
//! the alias resolved by `frank_loader::models::expand_alias`, the same call a lane spawn uses.
//! Enter on a row queues a `modelRoles` write; the chat owns that file. The docked Roles tab saves
//! a role's model, thinking level and `task.panels` entry from here, through `frank_settings`, and
//! its fallback chain into the role's `agent.md`, through `frank_config::seat_file`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

use frank_ai::catalog::ModelRow;
use frank_config::seat_file;
use frank_loader::{RoleFolder, RoleRoots};
use frank_loader::models::expand_alias;
use frank_runtime::runtime::setup::Setup;
use frank_settings::Origin;
use frank_settings::task::TaskSettings;
use frank_settings::toml::{Table, Value};
use frank_loader::{Effort, RoleSpec};
use frank_sidebar::models::{self, Catalog, ModelStats};
use frank_sidebar::models_roles_view::{self, RoleSave, SavedRoles};
use frank_sidebar::role_layers::{LayerSource, ResolvedLayer};
use frank_panel_wire::{CellOwner, FileRowKind, ModelRowView, ModelsInfo, UsageInfo};

use super::super::Ui;
use super::super::panel::{drop_panel_setup, panel_setup};

pub(super) fn publish(ui: &Ui<'_>) {
    let Some(document) = ui.document.as_ref() else {
        return;
    };
    let Some(info) = document.models.as_ref() else {
        return;
    };
    let seats = seat_counts(info);
    let usage = document.usage.as_ref();
    let calls = call_counts(usage);
    let prompts = latest_prompts(usage);
    let rows = info
        .models
        .iter()
        .map(|row| {
            let tokens = row.usage_tokens;
            let stats = ModelStats {
                calls: calls.get(&row.id).copied().unwrap_or(0),
                failures_unknown: true,
                input_tokens: tokens.unwrap_or(0),
                input_tokens_unknown: tokens.is_none(),
                output_tokens_unknown: true,
                latest_prompt: prompts.get(&row.id).map(|(_, prompt)| *prompt),
                seats: seats.get(&row.id).copied().unwrap_or(0),
                ..ModelStats::default()
            };
            (row.id.clone(), stats)
        })
        .collect();
    models::publish((
        rows,
        None,
        true,
        Catalog::Ok(Box::new(catalog(info))),
    ));
    models_roles_view::set_host_save(true);
    let chat_model = compose_id(document.model.provider.as_deref(), &document.model.id);
    models_roles_view::set_active_root(
        None,
        &chat_model,
        document.model.thinking_level.as_deref().unwrap_or_default(),
    );
    let (known, facts) = picker_rows(&info.models);
    // This runs on every publish on the chat's thread, so the settings and the role folders are
    // read from the held setup, not from disk.
    let trust_override = ui.chat.trust_override();
    let who = frank_settings::who_user("roles-tab", ui.chat.session_id().as_deref());
    let (levels, panels) = panel_setup(ui.agent_dir, trust_override)
        .map(|held| {
            let chains = held.role_chains.get_or_init(|| saved_chains(&held.setup));
            show_saved_roles(&held.setup, chains.clone(), trust_override, &who)
        })
        .unwrap_or_default();
    models_roles_view::set_panels(panels);
    models_roles_view::publish(role_rows(info, &document.model, &levels), known, facts);
}

/// The picker's option keys and the per-model facts its table draws, both keyed by `provider/id`.
fn picker_rows(
    rows: &[ModelRowView],
) -> (Vec<String>, BTreeMap<String, models_roles_view::ModelFacts>) {
    let mut known = Vec::with_capacity(rows.len());
    let mut facts = BTreeMap::new();
    for row in rows {
        let key = compose_id(Some(row.provider.as_str()), &row.id);
        facts.insert(
            key.clone(),
            models_roles_view::ModelFacts {
                id: row.id.clone(),
                name: row
                    .name
                    .clone()
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| row.id.clone()),
                provider: if row.provider.is_empty() {
                    key.split_once('/')
                        .map_or_else(|| "-".to_owned(), |(provider, _)| provider.to_owned())
                } else {
                    row.provider.clone()
                },
                reasoning: row.reasoning,
                input: row.input.clone(),
                context_window: row.window_tokens.filter(|tokens| *tokens > 0),
                max_tokens: row.max_tokens,
                accounts: row.accounts.clone(),
                input_price: row.input_price_nano_usd,
                output_price: row.output_price_nano_usd,
            },
        );
        known.push(key);
    }
    (known, facts)
}

/// `thinkingLevelsByRole` by role, then `task.panels` by role.
type RoleSettings = (BTreeMap<String, String>, BTreeMap<String, Vec<String>>);

/// The Roles rows for a host with no chat, built from `info`'s role and file rows under the docked
/// rows' rule. It also hands the Roles tab the merged catalog, for the picker and for the detail's
/// context window, which the docked feed takes from its document instead.
pub(crate) fn publish_standalone(trust_override: Option<bool>, mut info: ModelsInfo) {
    let who = frank_settings::who_here("roles-tab");
    let Some((setup, (levels, panels))) = load_role_settings(trust_override, &who) else {
        return;
    };
    let (mut known, mut facts) = (Vec::new(), BTreeMap::new());
    if let Ok(rows) = frank_ai::catalog::load_merged(&setup.agent_dir) {
        info.models = rows.into_iter().map(model_row_view).collect();
        models::publish((Vec::new(), None, true, Catalog::Ok(Box::new(catalog(&info)))));
        (known, facts) = picker_rows(&info.models);
    }
    // No chat session runs here, so the root row has no chat model or level to fall back on.
    let chat_model = frank_panel_wire::ModelInfo {
        id: String::new(),
        provider: None,
        thinking_level: None,
        window_tokens: None,
    };
    models_roles_view::set_panels(panels);
    models_roles_view::publish(role_rows(&info, &chat_model, &levels), known, facts);
}

/// The files a role can be read from, as the last poll saw them: the flat `agents/*.md` files and
/// every file in a `roles/<name>/` folder, of the agent directory and a trusted project. The
/// standalone column polls this beside its settings files, so a role another process adds or
/// removes reloads the page.
pub(crate) struct RoleFiles {
    pub(crate) roots: RoleRoots,
    seen: Vec<(PathBuf, u64, Option<SystemTime>)>,
}

impl RoleFiles {
    pub(crate) fn new(roots: RoleRoots) -> Self {
        let mut files = Self {
            roots,
            seen: Vec::new(),
        };
        files.seen = files.stamps();
        files
    }

    /// Whether a role file was created, deleted or rewritten since the last call.
    pub(crate) fn changed(&mut self) -> bool {
        let now = self.stamps();
        let moved = now != self.seen;
        self.seen = now;
        moved
    }

    fn stamps(&self) -> Vec<(PathBuf, u64, Option<SystemTime>)> {
        // A directory that is absent or cannot be read has no entries.
        let entries = |dir: PathBuf| {
            std::fs::read_dir(dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
        };
        let mut paths = Vec::new();
        for base in std::iter::once(&self.roots.agent_dir).chain(&self.roots.project) {
            paths.extend(entries(base.join(&self.roots.agents)));
            paths.extend(entries(base.join(&self.roots.roles)).flat_map(entries));
        }
        paths.sort();
        paths
            .into_iter()
            .map(|path| {
                let meta = std::fs::metadata(&path).ok();
                let len = meta.as_ref().map_or(0, std::fs::Metadata::len);
                let modified = meta.and_then(|meta| meta.modified().ok());
                (path, len, modified)
            })
            .collect()
    }
}

/// The role settings read from disk now, for a host with no chat.
fn load_role_settings(trust_override: Option<bool>, who: &str) -> Option<(Setup, RoleSettings)> {
    let setup = Setup::load(trust_override).ok()?;
    let saved = show_saved_roles(&setup, saved_chains(&setup), trust_override, who);
    Some((setup, saved))
}

/// `thinkingLevelsByRole` and `task.panels` as `setup` holds them. A saved level is what a role's
/// row shows; a settings file that does not read leaves the role's own value and no panels. Both
/// hosts call this before the Roles rows draw, so it also hands the Roles tab the rows as the
/// files hold them and the saver that writes them.
fn show_saved_roles(
    setup: &Setup,
    chains: BTreeMap<String, Vec<String>>,
    trust_override: Option<bool>,
    who: &str,
) -> RoleSettings {
    let settings = &setup.loaded.settings;
    models_roles_view::set_saved(SavedRoles {
        models: settings.model_roles.clone(),
        levels: settings.thinking_levels_by_role.clone(),
        chains,
    });
    let who = who.to_owned();
    models_roles_view::set_saver(Box::new(move |save| write_role(trust_override, &who, save)));
    (settings.thinking_levels_by_role.clone(), settings.get::<TaskSettings>().panels.clone())
}

/// Each role folder a lane launch would read, by name and folded onto its `extends` base: the
/// nearest one wins, and a nearest one that does not read hides the farther ones.
fn role_folders(setup: &Setup) -> BTreeMap<String, Option<RoleFolder>> {
    let roots = setup.role_roots();
    let found = frank_loader::scan(&roots, &mut Vec::new());
    let folded = frank_loader::fold_extends(&found, roots.max_extends_depth);
    found
        .into_iter()
        .zip(folded)
        .map(|(found, folded)| {
            let name = found.map_or_else(|skipped| skipped.name, |folder| folder.name);
            (name, folded.ok())
        })
        .collect()
}

/// The `role.toml` that sets the role's model or chain, which then wins over its `agent.md`.
fn overriding_file(folder: &RoleFolder) -> Option<&std::path::Path> {
    ["model", "fallback_chain"]
        .into_iter()
        .find(|field| folder.sources.field(field) == Some("role.toml"))
        .and_then(|field| folder.sources.field_path(field))
}

/// The fallbacks of each role whose `agent.md` holds its chain: the `model` entries after the first.
fn saved_chains(setup: &Setup) -> BTreeMap<String, Vec<String>> {
    role_folders(setup)
        .into_iter()
        .filter_map(|(name, folder)| {
            let folder = folder?;
            folder.sources.path("agent.md")?;
            if overriding_file(&folder).is_some() {
                return None;
            }
            let (_, fallbacks) = folder.agent.models.split_first()?;
            Some((name, fallbacks.to_vec()))
        })
        .collect()
}

/// A catalog row in the form the docked chat's document lists it.
fn model_row_view(row: ModelRow) -> ModelRowView {
    let model = row.model;
    ModelRowView {
        name: (model.name != model.id).then_some(model.name),
        id: model.id,
        provider: model.provider,
        home: false,
        window_tokens: model.context_window.map(u64::from),
        usage_tokens: None,
        reasoning: Some(model.reasoning),
        // The wire word of a modality is its serde name.
        input: model
            .input
            .iter()
            .filter_map(|modality| serde_json::to_value(modality).ok()?.as_str().map(str::to_owned))
            .collect(),
        max_tokens: model.max_tokens,
        accounts: row.accounts,
        input_price_nano_usd: model.cost.rates.input.map(|price| price.0),
        output_price_nano_usd: model.cost.rates.output.map(|price| price.0),
    }
}

/// Writes one Roles tab value, after backing up the file it goes in.
fn write_role(trust_override: Option<bool>, who: &str, save: &RoleSave) -> Result<(), String> {
    let setup = Setup::load(trust_override).map_err(|error| format!("{error:#}"))?;
    let written = match save {
        RoleSave::Model { role, value } => {
            write_row(&setup, "modelRoles", role, value.as_deref(), who)
        }
        RoleSave::Thinking { role, value } => {
            write_row(&setup, "thinkingLevelsByRole", role, value.as_deref(), who)
        }
        RoleSave::Panel { role, entries } => write_panel(&setup, role, entries, who),
        RoleSave::Fallbacks { role, entries } => write_chain(&setup, role, entries),
    };
    drop_panel_setup();
    written
}

/// The layer file that already sets `key`, else the global file. A row a profile or the `--config`
/// overlay sets wins over any layer file, so it is refused.
fn settings_file(setup: &Setup, key: &str) -> Result<PathBuf, String> {
    match setup.loaded.origin(key) {
        Some(Origin::Profile(profile)) => {
            return Err(format!("{key} is set by profile {profile}; edit that profile instead"));
        }
        Some(Origin::Overlay) => {
            return Err(format!("{key} is set by the --config overlay of this run"));
        }
        Some(Origin::File(_)) | None => {}
    }
    let layer = setup
        .loaded
        .source(key)
        .filter(|path| !frank_settings::is_layer_of(path, &setup.global_file));
    frank_settings::try_resolved_layer_path(layer.unwrap_or(&setup.global_file))
        .map_err(|error| format!("{error:#}"))
}

fn write_row(
    setup: &Setup,
    table: &str,
    role: &str,
    value: Option<&str>,
    who: &str,
) -> Result<(), String> {
    let file = settings_file(setup, &format!("{table}.{role}"))?;
    frank_config::model_row::backup(&file)?;
    save_settings(&file, || frank_settings::save_table_row_by(&file, table, role, value, who))
}

fn write_panel(setup: &Setup, role: &str, entries: &[String], who: &str) -> Result<(), String> {
    let key = format!("task.panels.{role}");
    let file = settings_file(setup, &key)?;
    // A dot would nest the dotted key one table deeper than the panel.
    if role.contains('.') {
        return Err(format!("{key}: a panel's role name cannot contain '.'"));
    }
    let rows = frank_ai::catalog::load_merged(&setup.agent_dir)
        .map_err(|error| format!("{error:#}"))?;
    let mut bare_ids: Vec<&str> = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(error) = frank_settings::task_reviewers::reviewer_level_error(entry) {
            return Err(format!("{key}: {error}"));
        }
        let (id, _) = frank_settings::task_reviewers::split_reviewer(entry);
        if bare_ids.contains(&id) {
            return Err(format!(
                "{key}: duplicate reviewer id \"{id}\"; one entry per model"
            ));
        }
        bare_ids.push(id);
        frank_ai::catalog::find_in_rows(&rows, id).map_err(|error| format!("{key}: {error:#}"))?;
    }
    frank_config::model_row::backup(&file)?;
    let mut edit = frank_settings::Edit::new();
    edit.set_owned(key, entries.to_vec());
    save_settings(&file, || frank_settings::save_scope_by(&file, &edit, who))
}

/// The text of a file this tab has written: before its first write and after its latest.
struct Texts {
    first: String,
    last: String,
}

/// Undo must give back the author's own formatting, which the writers rewrite or leave an empty
/// row behind in, so each written file's first text is kept to write back.
static WRITTEN: Mutex<BTreeMap<PathBuf, Texts>> = Mutex::new(BTreeMap::new());

/// Runs `write` on `path`, handing it the text from before this tab's first write. That starts
/// over when someone else has written the file since. `None` when the file does not read.
fn keeping_first(
    path: &Path,
    write: impl FnOnce(Option<&str>) -> Result<(), String>,
) -> Result<(), String> {
    let mut written = WRITTEN.lock().unwrap_or_else(PoisonError::into_inner);
    let Ok(current) = std::fs::read_to_string(path) else {
        return write(None);
    };
    let first = match written.get(path) {
        Some(texts) if texts.last == current => texts.first.clone(),
        _ => current,
    };
    write(Some(&first))?;
    let last = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    written.insert(path.to_path_buf(), Texts { first, last });
    Ok(())
}

/// Runs a settings `save` on `file`, then writes the first text back when the saved one means the
/// same.
fn save_settings(file: &Path, save: impl FnOnce() -> anyhow::Result<()>) -> Result<(), String> {
    keeping_first(file, |first| {
        save().map_err(|error| format!("{error:#}"))?;
        let Some(first) = first else {
            return Ok(());
        };
        let saved = std::fs::read_to_string(file)
            .map_err(|error| format!("cannot read {}: {error}", file.display()))?;
        if saved != first && meaning(first).is_some_and(|table| meaning(&saved) == Some(table)) {
            frank_fs::durable_write::durable_write(file, first.as_bytes())
                .map_err(|error| format!("cannot write {}: {error:#}", file.display()))?;
        }
        Ok(())
    })
}

/// A TOML layer without its empty panels and tables, which mean the same as absent ones. `None`
/// for text that is not TOML, so a YAML layer stays as the save left it.
fn meaning(text: &str) -> Option<Table> {
    let mut table: Table = text.parse().ok()?;
    if let Some(panels) = table
        .get_mut("task")
        .and_then(|task| task.get_mut("panels"))
        .and_then(Value::as_table_mut)
    {
        panels.retain(|_, panel| panel.as_array().is_none_or(|entries| !entries.is_empty()));
    }
    drop_empty_tables(&mut table);
    Some(table)
}

fn drop_empty_tables(table: &mut Table) {
    table.retain(|_, value| {
        let Value::Table(child) = value else {
            return true;
        };
        drop_empty_tables(child);
        !child.is_empty()
    });
}

/// Writes `entries` after the first entry of the `model` list in the role's `agent.md`, as
/// `frank config set seat.<seat>.chain` writes that list.
fn write_chain(setup: &Setup, role: &str, entries: &[String]) -> Result<(), String> {
    let folder = role_folders(setup).remove(role).flatten();
    let (folder, path) = folder
        .as_ref()
        .and_then(|folder| Some((folder, folder.sources.path("agent.md")?)))
        .ok_or_else(|| format!("{role} has no agent.md to save the chain in"))?;
    // The path is then the `extends` base's file, which every role built on it reads.
    if !folder.own_agent {
        return Err(format!(
            "{role} has no agent.md of its own; its chain comes from {}",
            path.display()
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let held = seat_file::read_models(&text)?;
    let Some(first) = held.first() else {
        return Err(format!(
            "{} names no model; set a model in its agent.md first",
            path.display()
        ));
    };
    if let Some(winner) = overriding_file(folder) {
        return Err(format!(
            "{} sets the model or fallback_chain of {role} and wins over agent.md; edit that file",
            winner.display()
        ));
    }
    let rows = frank_ai::catalog::load_merged(&setup.agent_dir)
        .map_err(|error| format!("{error:#}"))?;
    for entry in entries.iter().filter(|entry| !held.contains(entry)) {
        match entry.strip_prefix('@') {
            Some(alias) if setup.loaded.settings.model_roles.contains_key(alias) => {}
            Some(_) => return Err(format!("{entry} is not a modelRoles row")),
            None => {
                frank_ai::catalog::find_in_rows(&rows, entry)
                    .map_err(|error| format!("{error:#}"))?;
            }
        }
    }
    let mut list = vec![first.clone()];
    list.extend_from_slice(entries);
    let next = seat_file::set_list(&text, "model", &list)?;
    keeping_first(path, |first| {
        // The first text means the same when it names the list being written.
        let same = first
            .filter(|first| seat_file::read_models(first).is_ok_and(|models| models == list));
        seat_file::write_with_backup(path, same.unwrap_or(&next))?;
        Ok(())
    })
}

/// `provider/id`, or `id` when the provider is absent or already prefixed.
fn compose_id(provider: Option<&str>, id: &str) -> String {
    match provider.filter(|provider| !provider.is_empty()) {
        Some(provider) if !id.starts_with(&format!("{provider}/")) => format!("{provider}/{id}"),
        _ => id.to_owned(),
    }
}

/// The catalog the tab prints context windows from, built from v2's rows: one entry per model v2
/// lists, its home model as the machine-wide one, and one role per `modelRoles` row.
fn catalog(info: &ModelsInfo) -> frank_sidebar::model_catalog::ModelsFile {
    use frank_sidebar::model_catalog::{
        DefaultsSection, ModelEntry, ModelsFile, RoleEntry,
    };
    let mut catalog = ModelsFile {
        defaults: DefaultsSection {
            global: info
                .models
                .iter()
                .find(|row| row.home)
                .map(|row| row.id.clone()),
            daemon: None,
        },
        ..ModelsFile::default()
    };
    for row in &info.models {
        let entry = ModelEntry {
            context_window: row.window_tokens,
            ..ModelEntry::default()
        };
        catalog.models.insert(row.id.clone(), entry);
    }
    for role in &info.roles {
        if let Some(model) = role.model.as_deref() {
            let entry = RoleEntry {
                model: Some(model.to_owned()),
                ..RoleEntry::default()
            };
            catalog.roles.insert(role.role.clone(), entry);
        }
    }
    catalog
}

/// Requests each model answered in the usage window. The grouping covers the whole window, where
/// the request list holds only the newest rows, so it is the count the tab prints.
fn call_counts(usage: Option<&UsageInfo>) -> HashMap<String, u64> {
    usage
        .map(|usage| {
            usage
                .by_model
                .iter()
                .map(|tally| (tally.key.clone(), tally.requests))
                .collect()
        })
        .unwrap_or_default()
}

/// The prompt size of each model's newest request, which the tab draws as how full that model's
/// context window ran. A request with no input count leaves the entry out rather than reading zero.
fn latest_prompts(usage: Option<&UsageInfo>) -> HashMap<String, (u64, u64)> {
    let mut newest: HashMap<String, (u64, u64)> = HashMap::new();
    for request in usage
        .map(|usage| usage.requests.as_slice())
        .unwrap_or_default()
    {
        let Some(input) = request.input else {
            continue;
        };
        let entry = newest.entry(request.model.clone()).or_insert((0, 0));
        if request.at_ms >= entry.0 {
            *entry = (request.at_ms, input);
        }
    }
    newest
}

/// How many roles run on each model id, which the tab prints as the row's seat count.
fn seat_counts(info: &ModelsInfo) -> HashMap<String, u32> {
    let mut counts = HashMap::new();
    for role in &info.roles {
        if let Some(model) = role.model.as_deref() {
            *counts.entry(model.to_owned()).or_default() += 1;
        }
    }
    counts
}

/// One row per role v2 lists: a role folder's own values first, then every `modelRoles` row that
/// folder does not already cover. A playbook row names no role, so it stays out.
fn role_rows(
    info: &ModelsInfo,
    chat_model: &frank_panel_wire::ModelInfo,
    levels: &BTreeMap<String, String>,
) -> Vec<ResolvedLayer> {
    // Build a BTreeMap from info.roles for alias resolution: role -> model
    let mut alias_map: BTreeMap<String, String> = BTreeMap::new();
    for role in &info.roles {
        if let Some(model) = &role.model {
            alias_map.insert(role.role.clone(), model.clone());
        }
    }

    let mut rows: Vec<ResolvedLayer> = info
        .files
        .iter()
        .filter(|file| file.kind == FileRowKind::Role)
        .map(|file| {
            let model = file.model.as_ref();
            let resolved_model = model.and_then(|cell| {
                expand_alias(&cell.value, &alias_map).or_else(|| Some(cell.value.clone()))
            });
            let is_root = file.name == "root" && !chat_model.id.is_empty();
            let spec_model = if is_root {
                Some(compose_id(chat_model.provider.as_deref(), &chat_model.id))
            } else {
                resolved_model
            };
            let spec_reasoning = match levels.get(&file.name) {
                Some(level) => effort(level),
                None if is_root && file.thinking.is_none() => {
                    chat_model.thinking_level.as_deref().and_then(effort)
                }
                None => file.thinking.as_deref().and_then(effort),
            };
            ResolvedLayer {
                role: file.name.clone(),
                subrole: None,
                spec: RoleSpec {
                    model: spec_model,
                    reasoning: spec_reasoning,
                    fallback_chain: Some(file.fallbacks.clone()),
                    ..RoleSpec::default()
                },
                source: model.map_or(LayerSource::Unresolved, |cell| source(cell.owner)),
                error: None,
            }
        })
        .collect();
    for role in &info.roles {
        if let Some(row) = rows.iter_mut().find(|row| row.role == role.role) {
            // A folder row with no model takes the role's modelRoles model, as the loader does.
            if row.spec.model.is_none() {
                if let Some(model) = &role.model {
                    row.spec.model = expand_alias(model, &alias_map)
                        .or_else(|| Some(model.clone()));
                    row.source = LayerSource::ModelsToml;
                }
            }
            continue;
        }
        let resolved_model = role
            .model
            .as_ref()
            .and_then(|m| expand_alias(m, &alias_map).or_else(|| Some(m.clone())));
        let is_root = role.role == "root" && !chat_model.id.is_empty();
        let spec_model = if is_root {
            Some(compose_id(chat_model.provider.as_deref(), &chat_model.id))
        } else {
            resolved_model
        };
        let spec_reasoning = match levels.get(&role.role) {
            Some(level) => effort(level),
            None if is_root => chat_model.thinking_level.as_deref().and_then(effort),
            None => None,
        };
        rows.push(ResolvedLayer {
            role: role.role.clone(),
            subrole: None,
            spec: RoleSpec {
                model: spec_model,
                reasoning: spec_reasoning,
                ..RoleSpec::default()
            },
            source: LayerSource::ModelsToml,
            error: None,
        });
    }
    rows
}

/// The file v2 would write a role's model to, as the column old Frank prints: a role's own TOML or
/// the profile it inherits from is a layer file, and a `modelRoles` row is `models.toml`.
fn source(owner: CellOwner) -> LayerSource {
    match owner {
        CellOwner::RoleToml | CellOwner::ProfileToml => LayerSource::RoleFile,
        CellOwner::Playbook => LayerSource::Unresolved,
    }
}

fn effort(level: &str) -> Option<Effort> {
    match level.trim().to_ascii_lowercase().as_str() {
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        "xhigh" => Some(Effort::Xhigh),
        "max" => Some(Effort::Max),
        _ => None,
    }
}
