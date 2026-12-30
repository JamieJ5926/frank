//! One immutable config generation per load or reload (L3), read by every session and lane, never
//! mutated. This module holds `Generation`, the `Catalog` it indexes, and the reload result types.
//!
//! Source: Process Design section 9; old Frank `crates/frank_loader/src/lib.rs:44-59` for the
//! keep-previous-on-error rule.

use std::collections::{BTreeMap, HashMap};
use std::collections::hash_map::DefaultHasher;
use std::ffi::OsString;
use std::fs;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use frank_ai::accounts::AccountsFile;
use frank_ai::catalog::{ModelRow, SkippedModel, SkippedRow, USER_MODELS_FILE};
use frank_config::app::{APP_CONFIG_ENV, AppDoc};
use frank_loader::plugins::{self, Plugin};
use frank_loader::profile::PROFILES_DIR;
use frank_loader::skills::Skill;
use frank_ext_wire::ext::ResourceRoots;

use frank_archive::accounts;
use crate::runtime::setup::{LoaderInput, Setup, loader_inputs};
use frank_theme::chat_theme::{RunLook, hold_run_look};
use serde::{Deserialize, Serialize};

use frank_mcp::mcp::reload::SurfaceResult;
use crate::runtime::usable_default_model;
use frank_settings::{self, Settings};
use crate::templates::PromptTemplate;
use frank_config::meta::{Apply, SettingMeta};
use frank_loader::Seats;
use frank_loader::playbook::PlaybookFile;

/// One config input a reload re-reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Surface {
    /// The settings file.
    Settings,
    /// The model definitions.
    Models,
    /// The account definitions.
    Accounts,
    /// The subagent seat files.
    Seats,
    /// The skill files.
    Skills,
    /// The theme files.
    Themes,
    /// The child process definitions. `Chat::reload` fills this row from the MCP diff, and
    /// `RowDiff::onto` lays the registry's row changes over it. `reload` leaves it unchanged.
    Children,
}

/// The result of one reload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadOutcome {
    /// The id of the new generation.
    pub generation: u64,
    /// One row per surface, in `Surface` order.
    pub surfaces: Vec<(Surface, SurfaceResult)>,
    /// The system prompt row. `Applied` lists the changed section names in `new_agent`, never the
    /// text. A reply from an older daemon has no such field, so it reads as `Unchanged`.
    #[serde(default)]
    pub prompt: SurfaceResult,
}

impl ReloadOutcome {
    /// The kept error of one surface by name (`Models`, `Accounts`, ...), when it failed to load, as
    /// `Surface: error`.
    pub fn kept_error_for(&self, wanted: &str) -> Option<String> {
        self.surfaces.iter().find_map(|(surface, result)| match result {
            SurfaceResult::Kept { error } if format!("{surface:?}") == wanted => {
                Some(format!("{surface:?}: {error}"))
            }
            _ => None,
        })
    }
}

/// The model rows one generation reads: the shipped catalog with the user's `models.toml` merged
/// over it.
pub struct Catalog {
    rows: Vec<ModelRow>,
    /// The rows a cold start left out, so an id that names one gives its reason.
    skipped: Vec<SkippedRow>,
    /// The stamp of `models.toml` taken before it was read, so an edit that lands during the read
    /// reads as moved.
    stamp: u64,
}

impl Catalog {
    /// Reads the catalog once, with `agent_dir/models.toml` merged over the shipped rows. One bad
    /// row is an error, so a reload keeps the rows it holds.
    pub fn load(agent_dir: &Path) -> Result<Self> {
        let stamp = models_stamp(agent_dir);
        Ok(Self {
            rows: frank_ai::catalog::load_merged(agent_dir)?,
            skipped: Vec::new(),
            stamp,
        })
    }

    /// [`Catalog::load`] for a cold start, which has no earlier rows to keep: a bad row is left
    /// out with one warning on stderr.
    pub fn load_skipping_bad_rows(agent_dir: &Path) -> Result<Self> {
        let stamp = models_stamp(agent_dir);
        let loaded = frank_ai::catalog::load_lenient(agent_dir)?;
        loaded.warn();
        Ok(Self {
            rows: loaded.rows,
            skipped: loaded.skipped,
            stamp,
        })
    }

    /// Whether `models.toml` in `agent_dir` changed since this catalog was read.
    pub fn is_stale(&self, agent_dir: &Path) -> bool {
        models_stamp(agent_dir) != self.stamp
    }

    /// The rows in catalog order. Shipped order holds; user rows that overlay no shipped row come
    /// after it.
    pub fn rows(&self) -> &[ModelRow] {
        &self.rows
    }

    /// The row `id` selects. The row whose canonical `provider/id` equals `id` wins. Otherwise
    /// the bare model id must name exactly one row: two or more is an error listing them as
    /// `provider/id`, and no match is an error listing the configured ids. An id that names a
    /// skipped row is an error giving the row's reason.
    pub fn find(&self, id: &str) -> Result<ModelRow> {
        frank_ai::catalog::find_or_skipped(&self.rows, &self.skipped, id)
    }

    /// The row of the first selector in `selectors` the catalog finds and whose provider is not in
    /// `disabled`, with one note for each selector passed over before it. A profile row list is read
    /// this way: first resolvable, on row wins.
    pub fn first_found(
        &self,
        selectors: &[String],
        disabled: &[String],
    ) -> (Option<ModelRow>, Vec<String>) {
        let mut skipped = Vec::new();
        for selector in selectors {
            match self.find(selector) {
                Ok(row) if disabled.contains(&row.model.provider) => skipped.push(format!(
                    "profile row {selector} skipped: provider {} is off (disabledProviders)",
                    row.model.provider
                )),
                Ok(row) => return (Some(row), skipped),
                Err(error) => skipped.push(format!("profile row {selector} skipped: {error}")),
            }
        }
        (None, skipped)
    }
}

/// One config generation: every surface a turn or a task child reads, loaded once from `setup`.
/// A reload builds a new one.
#[derive(Clone)]
pub struct Generation {
    /// The generation number. A fresh load is 1; `/reload` assigns the next number.
    pub id: u64,
    /// The mtimes of the global and project settings files this generation read, taken from its own
    /// setup. `settings_changed` compares them with the files as they stand.
    pub settings_stamp: Option<(SystemTime, SystemTime)>,
    /// Read by `settings`, and by the child path for the agent dir and the project config
    /// directory.
    pub setup: Arc<Setup>,
    /// Read by the chat's root route and by the child path to resolve model rows with `find`.
    pub catalog: Arc<Catalog>,
    /// Read by the chat's root route and by the child path to build each row's route with
    /// `accounts::route_for_row`.
    pub accounts: Arc<AccountsFile>,
    /// Read by the `task` tool for the seats it can name and the seat a child runs.
    pub seats: Arc<Seats>,
    /// Warnings from the skills, templates and accounts loads, each already starting with `warning: `.
    pub resource_warnings: Vec<String>,
    /// Read by the chat for its system prompt and `/skill` expansion, and by a child's prompt.
    pub skills: Arc<[Skill]>,
    /// Read by the parent chat when it expands a prompt template.
    pub templates: Arc<[PromptTemplate]>,
    /// Read by the parent chat when it expands a `/playbook:` command.
    pub playbooks: Arc<[PlaybookFile]>,
    /// The Claude plugin folders that supplied resources to this generation, for the extensions
    /// list and `frank ext list`.
    pub plugins: Arc<[Plugin]>,
    /// The resource roots the connected extensions advertised. Extra roots a registry adds after
    /// the load arrive through `with_extension_roots`, and a reload re-applies them.
    pub extension_roots: Arc<[ResourceRoots]>,
    /// The look the theme file resolves to, unread while it can only be a built-in one. A reload
    /// re-resolves it, and the chat repaints from the files on its own, so a theme edit needs no
    /// restart. A broken theme file does not fail the load, because print mode never reads a
    /// theme; the chat reports it when it resolves its own look, and a reload reports it as kept
    /// previous.
    pub theme: RunLook,
    /// What lane builds read from this generation's files, filled by the first lane that needs it.
    pub memo: Memo,
}

/// The products a lane build computes from one generation's files. The daemon's restart resumes every
/// lane at once and each build reads them again on the runtime thread, so the first lane that
/// needs one keeps it for the rest. A clone is a new generation, so it starts empty: a reload, a settings
/// edit or a new extension root gives later lanes fresh products by construction.
#[derive(Default)]
pub struct Memo {
    /// The MCP servers the global and project config files name.
    pub(crate) mcp: OnceLock<frank_mcp::mcp::config::LoadedMcpConfig>,
    /// The deny policy of the generation's cwd, read again when its deny file's stamp moves.
    pub(crate) deny: Mutex<Option<DenyMemo>>,
    /// The last `task` name check's inputs, read again when an input file's stamp moves.
    task_check: Mutex<Option<TaskCheck>>,
}

/// The seats and task settings of one `task` name check and the stamp of the files they were read from.
struct TaskCheck {
    stamp: InputStamp,
    seats: Arc<Seats>,
    task: frank_settings::task::TaskSettings,
}

/// One read of the deny policy and the stamp of the deny file it was read from.
pub(crate) struct DenyMemo {
    /// The stamps of the session's deny file and, in a linked worktree, its main checkout's deny file.
    pub(crate) stamp: (Option<FileStamp>, Option<FileStamp>),
    pub(crate) read: Result<frank_agent::safety_gate::DenyPolicy, String>,
}

/// The mtime, ctime, size and inode of a file, or `None` when it is absent: what a memo of the file's
/// contents keys on, so an edit (an in-place write or a rename) moves it. The ctime moves even when a
/// writer puts the old mtime and size back.
pub(crate) type FileStamp = (SystemTime, i64, i64, u64, u64);

pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    stamp_meta(&fs::metadata(path).ok()?)
}

fn stamp_meta(meta: &fs::Metadata) -> Option<FileStamp> {
    Some((meta.modified().ok()?, meta.ctime(), meta.ctime_nsec(), meta.size(), meta.ino()))
}

/// The files and directories one load consults, each with the stamp it had before the load, so a write
/// during the load is read again at the next use. A directory's stamp moves when an entry is added,
/// removed or renamed, so checking the list again takes `stat` calls only: nothing is opened or listed.
#[derive(Default)]
pub(crate) struct Watched(Vec<(PathBuf, Option<FileStamp>)>);

impl Watched {
    /// Watches `path`, present or absent.
    pub(crate) fn path(&mut self, path: PathBuf) {
        let stamp = file_stamp(&path);
        self.0.push((path, stamp));
    }

    /// Watches `dir` and each entry directly in it, and returns the entries.
    pub(crate) fn listing(&mut self, dir: &Path) -> Vec<PathBuf> {
        self.path(dir.to_path_buf());
        let Ok(read) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let entries: Vec<PathBuf> = read.flatten().map(|entry| entry.path()).collect();
        for entry in &entries {
            self.path(entry.clone());
        }
        entries
    }

    pub(crate) fn unmoved(&self) -> bool {
        self.0.iter().all(|(path, stamp)| file_stamp(path) == *stamp)
    }
}

/// Products read from files, one per key of the inputs that select them, each used while everything it
/// was read from is unmoved. The lock is not held across a load.
pub(crate) struct Kept<K, V>(Mutex<Vec<(K, Arc<Watched>, V)>>);

impl<K, V> Default for Kept<K, V> {
    fn default() -> Self {
        Self(Mutex::new(Vec::new()))
    }
}

impl<K: PartialEq, V: Clone> Kept<K, V> {
    pub(crate) fn get(&self, key: &K) -> Option<V> {
        let (watched, value) = {
            let held = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let (_, watched, value) = held.iter().find(|(held, ..)| held == key)?;
            (Arc::clone(watched), value.clone())
        };
        watched.unmoved().then_some(value)
    }

    pub(crate) fn keep(&self, key: K, watched: Watched, value: V) {
        let mut held = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        held.retain(|(held, ..)| *held != key);
        held.push((key, Arc::new(watched), value));
    }
}

/// `frank_config::app::load` as the files stand, parsed again only when a file it was read from moved:
/// the `FRANK_APP_CONFIG` file, and the text-table files. An error is not kept. The key holds the
/// variable and the shipped assets directory, so a repointed install reads its own text files.
pub fn kept_app() -> Result<Arc<AppDoc>> {
    static KEPT: LazyLock<Kept<(Option<OsString>, Option<PathBuf>), Arc<AppDoc>>> =
        LazyLock::new(Kept::default);
    let key = (
        std::env::var_os(APP_CONFIG_ENV),
        frank_fs::assets::shipped_dir().ok(),
    );
    if let Some(app) = KEPT.get(&key) {
        return Ok(app);
    }
    let load = || frank_config::app::load(frank_theme::chat_theme::reject_moved_keys);
    let mut watched = Watched::default();
    if let Some(file) = &key.0 {
        watched.path(PathBuf::from(file));
    }
    let config_files = watched.0.len();
    if let Some(dir) = &key.1 {
        for file in frank_config::text::shipped_files(dir) {
            watched.path(file);
        }
    }
    let mut app = load()?;
    if !app.text.file.as_os_str().is_empty() {
        // A named text table replaces the shipped one, and only the parse names it: stamp it, then
        // load again so the stamp predates the read that is kept.
        watched.0.truncate(config_files);
        watched.path(app.text.file.clone());
        app = load()?;
    }
    let app = Arc::new(app);
    KEPT.keep(key, watched, Arc::clone(&app));
    Ok(app)
}

/// What a setup has read from the profile, playbook and prompt text files. Every lane start asks for
/// them several times, so the setup the generation holds keeps them; a reloaded setup starts empty.
#[derive(Default)]
pub(crate) struct KeptReads {
    /// By agent directory, seed directory and requested profile name.
    pub(crate) profile: Kept<(PathBuf, PathBuf, String), frank_loader::profile::Selected>,
    /// By the playbook sources in order (kind and path): the playbooks and the load's warnings.
    pub(crate) playbooks: Kept<Vec<(u8, PathBuf)>, (Arc<[PlaybookFile]>, Arc<[String]>)>,
    /// By agent directory and seed directory.
    pub(crate) texts: Kept<(PathBuf, PathBuf), Arc<crate::prompt::PromptTexts>>,
}

impl Clone for Memo {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Generation {
    /// Loads every surface once. Skills and templates warnings go to `resource_warnings`.
    pub fn load(setup: Arc<Setup>) -> Result<Self> {
        let contributed = contribute(&setup, &[])?;
        let seats = Seats::load_with(&setup.role_roots(), &contributed.agents);
        let (skills, templates, playbooks, mut resource_warnings) =
            load_resources(&setup, &contributed)?;
        let auth_dir = accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
        let accounts_loaded = accounts::load(&setup.agent_dir, auth_dir)?;
        resource_warnings.extend(accounts_loaded.warnings);
        Ok(Self {
            id: 1,
            settings_stamp: Some(setup.settings_stamp),
            catalog: Arc::new(Catalog::load_skipping_bad_rows(&setup.agent_dir)?),
            accounts: Arc::new(accounts_loaded.file),
            seats: Arc::new(seats),
            resource_warnings,
            skills: skills.into(),
            templates: templates.into(),
            playbooks: playbooks.into(),
            plugins: contributed.plugins.into(),
            extension_roots: Arc::from([]),
            theme: hold_run_look(
                setup.loaded.settings.theme_name(),
                setup.run_off.themes,
                &setup.agent_dir,
            )?,
            memo: Memo::default(),
            setup,
        })
    }

    /// The same generation with the seats, skills, prompt templates and playbooks of `roots` added:
    /// the directories the connected extensions advertise. Built once, after the extension registry
    /// opens, because the roots arrive in its handshake. The id stays the same, since nothing but a
    /// resource set changed, and the settings, catalog and accounts are read again not at all.
    pub fn with_extension_roots(current: &Generation, roots: Vec<ResourceRoots>) -> Result<Self> {
        let contributed = contribute(&current.setup, &roots)?;
        let seats = Seats::load_with(&current.setup.role_roots(), &contributed.agents);
        let (skills, templates, playbooks, mut resource_warnings) =
            load_resources(&current.setup, &contributed)?;
        let auth_dir = accounts::auth_dir(current.setup.global_only.settings.auth_dir.as_deref());
        resource_warnings.extend(accounts::load(&current.setup.agent_dir, auth_dir)?.warnings);
        Ok(Self {
            seats: Arc::new(seats),
            skills: skills.into(),
            templates: templates.into(),
            playbooks: playbooks.into(),
            plugins: contributed.plugins.into(),
            extension_roots: roots.into(),
            resource_warnings,
            ..current.clone()
        })
    }

    /// Seats and task settings as the files stand, for a `task` name check. The held generation
    /// is the turn-start snapshot; a role folder or preset written this turn is on disk and is
    /// not in it. `reload_seats` and `reload_settings` are the loaders a reload uses, not a
    /// second parser. A settings read that fails takes the settings that last loaded: in a process
    /// that published an owner of them (`publish_last_loaded`, the daemon) its answer for this
    /// directory, else the ones this generation last read. The result is kept until the
    /// stamp of the files both loaders read moves; every call walks them, with no TTL.
    pub fn task_check_inputs(&self) -> (Arc<Seats>, frank_settings::task::TaskSettings) {
        let mut inputs = loader_inputs(&self.setup);
        // A profile's `[settings]` can come from the seed, and an extension's roles from its roots.
        inputs.push(LoaderInput::Tree(self.setup.seed().join(PROFILES_DIR), 4));
        inputs.extend(
            self.extension_roots
                .iter()
                .flat_map(|roots| &roots.agents)
                .map(|dir| LoaderInput::Tree(PathBuf::from(dir), 3)),
        );
        // Taken before the load, so a write during it is read again at the next call.
        let stamp = stamp_of(&inputs);
        let mut held = self.memo.task_check.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(check) = held.as_ref().filter(|check| check.stamp == stamp) {
            return (Arc::clone(&check.seats), check.task.clone());
        }
        let (seats, _) = reload_seats(&self.setup, &self.seats, &self.extension_roots);
        let (task, keep) =
            match reload_settings(&self.setup, self.setup.profile_override.as_deref()) {
                Ok((setup, _)) => (
                    setup
                        .loaded
                        .settings
                        .get::<frank_settings::task::TaskSettings>()
                        .clone(),
                    // The stamp covers this generation's seed; a moved `init.seedDir` is not kept.
                    setup.seed() == self.setup.seed(),
                ),
                Err(_) => (
                    last_task_settings(&self.setup)
                        .or_else(|| held.as_ref().map(|check| check.task.clone()))
                        .unwrap_or_else(|| {
                            self.settings().get::<frank_settings::task::TaskSettings>().clone()
                        }),
                    true,
                ),
            };
        *held = keep.then(|| TaskCheck {
            stamp,
            seats: Arc::clone(&seats),
            task: task.clone(),
        });
        (seats, task)
    }

    /// The merged settings of the run.
    pub fn settings(&self) -> &Settings {
        &self.setup.loaded.settings
    }

    /// The providers `frank provider off` switched off, from the global settings layer only. Every
    /// route site reads this, so a project file cannot turn a provider on or off for a route.
    pub fn disabled_providers(&self) -> &[String] {
        &self.setup.global_only.settings.disabled_providers
    }

    /// Whether a settings file changed since this generation read it. A missing stamp counts as changed.
    pub fn settings_changed(&self) -> bool {
        self.settings_stamp != Some(settings_files_stamp(&self.setup))
    }

    /// This generation with its settings read again, its accounts when `authDir` changed, and its
    /// model rows when `models.toml` changed. `None` when nothing changed or the changed settings
    /// do not parse, so a broken edit leaves the generation a turn already holds.
    pub fn reload_settings_if_changed(&self) -> Option<Self> {
        let settings_moved = self.settings_changed();
        let models_moved = self.catalog.is_stale(&self.setup.agent_dir);
        if !settings_moved && !models_moved {
            return None;
        }
        let (setup, settings_stamp) = if settings_moved {
            // Stamped before the read, so an edit during it reads as moved.
            let stamp = Some(settings_files_stamp(&self.setup));
            let (setup, _) = reload_settings(&self.setup, None).ok()?;
            (Arc::new(setup), stamp)
        } else {
            (Arc::clone(&self.setup), self.settings_stamp)
        };
        let accounts =
            if setup.global_only.settings.auth_dir != self.setup.global_only.settings.auth_dir {
                reload_accounts(&setup, &self.accounts).0
            } else {
                Arc::clone(&self.accounts)
            };
        let catalog = if models_moved {
            match Catalog::load(&setup.agent_dir) {
                Ok(catalog) => Arc::new(catalog),
                // A broken models.toml with no other change leaves the generation a turn already holds.
                Err(_) if !settings_moved => return None,
                Err(_) => Arc::clone(&self.catalog),
            }
        } else {
            Arc::clone(&self.catalog)
        };
        Some(Self {
            id: self.id + 1,
            settings_stamp,
            setup,
            accounts,
            catalog,
            ..self.clone()
        })
    }
}

/// The three surfaces a lane spawn resolves against: the seats, the `modelRoles` rows and the
/// default model, taken from a generation. A spawn's resolver holds one and rebuilds it when the
/// generation's input stamp moves.
#[derive(Debug, Clone)]
pub struct SpawnInputs {
    pub seats: Arc<Seats>,
    pub model_roles: BTreeMap<String, String>,
    /// The default model row's `provider/id`, which a seat naming no model falls back to.
    pub default_model: String,
}

impl SpawnInputs {
    /// The three surfaces `generation` holds.
    pub fn of(generation: &Generation) -> Result<Self> {
        Ok(Self {
            seats: Arc::clone(&generation.seats),
            model_roles: generation.settings().model_roles.clone(),
            default_model: default_key(generation)?,
        })
    }
}

/// The default model row's key, for [`SpawnInputs::of`].
fn default_key(generation: &Generation) -> Result<String> {
    let setup = &generation.setup;
    let configured = usable_default_model(
        &setup.loaded,
        &setup.app,
        &generation.catalog,
        generation.disabled_providers(),
    );
    let row = match configured {
        Ok(Some(row)) => Some(row),
        Ok(None) => setup.login_model(
            &generation.accounts,
            generation.catalog.rows(),
            generation.disabled_providers(),
        )?,
        // The default model's row was skipped: the daemon starts, and a spawn on the default names
        // that id, so its lane says why.
        Err(error) => match error.downcast_ref::<SkippedModel>() {
            Some(skipped) => return Ok(skipped.selector().to_owned()),
            None => return Err(error),
        },
    };
    Ok(row.map_or_else(String::new, |row| row.model.key().to_string()))
}

/// Rebuilds every surface from its file. A surface whose file fails to load keeps its previous
/// value and reports the error; the other surfaces still reload.
pub fn reload(current: &Generation) -> (Generation, ReloadOutcome) {
    reload_with_profile(current, None)
}

/// `reload`, with the session's profile switched to `profile` when one is given. The new profile
/// lives in the new generation's setup only, so no settings file changes and a later reload keeps it.
pub fn reload_with_profile(
    current: &Generation,
    profile: Option<&str>,
) -> (Generation, ReloadOutcome) {
    let settings_stamp = Some(settings_files_stamp(&current.setup));
    let (setup, settings) = match reload_settings(&current.setup, profile) {
        Ok((setup, result)) => (Arc::new(setup), result),
        Err(error) => (Arc::clone(&current.setup), kept(error)),
    };
    let (catalog, models) = reload_models(&setup.agent_dir, &current.catalog);
    let (accounts, accounts_result, account_warnings) = reload_accounts(&setup, &current.accounts);
    let roots = current.extension_roots.to_vec();
    let (seats, seats_result) = reload_seats(&setup, &current.seats, &roots);
    let (skills, templates, playbooks, plugins, mut resource_warnings, resources) =
        reload_resources(&setup, current, &roots);
    resource_warnings.extend(account_warnings);
    let (theme, theme_result) = reload_theme(&setup, &current.theme);
    let id = current.id + 1;
    let surfaces = vec![
        (Surface::Settings, settings),
        (Surface::Models, models),
        (Surface::Accounts, accounts_result),
        (Surface::Seats, seats_result),
        (Surface::Skills, resources),
        (Surface::Themes, theme_result),
        (Surface::Children, SurfaceResult::Unchanged),
    ];
    let next = Generation {
        id,
        memo: Memo::default(),
        settings_stamp,
        setup,
        catalog,
        accounts,
        seats,
        resource_warnings,
        skills,
        templates,
        playbooks,
        plugins,
        // A reload keeps the roots the loaded extensions advertised; a registry that connects a
        // new extension hands the next set in through `with_extension_roots`.
        extension_roots: current.extension_roots.clone(),
        theme,
    };
    (
        next,
        ReloadOutcome {
            generation: id,
            surfaces,
            prompt: SurfaceResult::Unchanged,
        },
    )
}

/// The mtimes of the global settings file and the project settings file of `setup`, as they stand.
pub fn settings_files_stamp(setup: &Setup) -> (SystemTime, SystemTime) {
    let project_file = setup
        .cwd
        .join(&setup.app.project_config_dir)
        .join(frank_settings::FILE);
    stamp_files(&setup.global_file, &project_file)
}

/// The mtimes of the two settings layers. A layer is `settings.toml`, or `settings.yaml` then
/// `settings.yml` when the toml is absent, the same order `frank_settings::load` reads. A layer with
/// none of the three has the Unix epoch as its mtime.
pub(crate) fn stamp_files(global_file: &Path, project_file: &Path) -> (SystemTime, SystemTime) {
    let mtime = |path: &Path| {
        let candidates = [
            path.to_owned(),
            path.with_extension("yaml"),
            path.with_extension("yml"),
        ];
        candidates
            .iter()
            .find_map(|candidate| {
                std::fs::metadata(candidate)
                    .and_then(|meta| meta.modified())
                    .ok()
            })
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    (mtime(global_file), mtime(project_file))
}

/// A fingerprint of every input file and directory a generation reads from disk. Two equal stamps
/// mean no input changed between them. Each entry folds its path, kind, size, mtime and ctime, so an
/// edit, create or delete moves it, and so does a same-length rewrite with an older mtime, since
/// ctime cannot be set back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputStamp(u64);

/// What a daemon image's start loads from its settings, in the order its start makes the loads: the setup
/// (`Setup::read_in`, with the trust its start resolves), the generation a lane runtime is built from, and the spawn
/// inputs that generation resolves (the default model), so a default model that does not resolve refuses the start
/// too. Returns the input stamp `load_stamped` took for the setup, before the generation reads its own files, so an
/// edit made during that read reads as newer. The reload check runs it on the live daemon, so it writes no file. Its process-wide effects are the
/// `[ai]` table of a named `[text]` file, installed by `frank_ai::text::install` (`config::load`), and one stderr
/// line per unread `models.toml` table and per skipped row (`frank_ai::catalog::load_lenient`). `Setup::apply_process_settings` and
/// `Setup::finish_start` are a start's alone; a start applies them to the setup after this returns.
pub fn load_start_in(cwd: PathBuf) -> Result<(InputStamp, Generation)> {
    let (setup, stamp) = load_stamped(|| Setup::read_in(cwd.clone(), None))?;
    let generation = Generation::load(Arc::new(setup))?;
    SpawnInputs::of(&generation)?;
    Ok((stamp, generation))
}

/// The most reads `load_stamped` makes of a setup whose settings files keep moving.
const MAX_LOADS: u32 = 3;

/// Reads a setup with `read` and returns it with its input stamp. The stamp is taken after the read,
/// because the settings name the files it covers, so a file the setup was read from and edited since
/// is in the stamp but not in the setup, and the setup is read again. Still moving at read `MAX_LOADS`, that
/// setup comes with the stamp taken before its read, so the next check sees the inputs moved.
pub fn load_stamped(mut read: impl FnMut() -> Result<Setup>) -> Result<(Setup, InputStamp)> {
    let mut before = None;
    let mut reads = 0;
    loop {
        let setup = read()?;
        let after = input_stamp(&setup);
        reads += 1;
        if !setup.read_moved() {
            return Ok((setup, after));
        }
        if let Some(before) = before.filter(|_| reads >= MAX_LOADS) {
            return Ok((setup, before));
        }
        before = Some(after);
    }
}

/// The input stamp to hold for a build over a setup that was read earlier and is not read again. When a
/// file it was read from moved since that read, it is a stamp the files as they stand do not give, so
/// the next check rebuilds once.
pub(crate) fn stamp_for_build(setup: &Setup) -> InputStamp {
    let stamp = input_stamp(setup);
    if setup.read_moved() {
        InputStamp(!stamp.0)
    } else {
        stamp
    }
}

/// The stamp over every input `setup` reads, the list `loader_inputs` returns plus the
/// `settings.d/` directory when it exists: both settings layers
/// (toml, then the yaml fallbacks), the trust store, `models.toml`, the accounts file, the seat roots,
/// and for the agent directory and the project config directory each loader's own names (skills,
/// prompt templates, playbooks, rules and `RULES.md`, `templates/`, the system prompt files, the MCP
/// config). The agent directory also contributes its profiles, base folder, plugins, themes, `hooks/`,
/// `hooks-disabled.txt` and context files. The TypeScript roots are the agent's `extensions/` and each
/// `extensions.tsRoots` entry. The settings-named roots are folded too. Each directory is folded only
/// as deep as its loader reads, except that a skill folder is folded three levels deep although its
/// loader reads without a limit. A state directory (sessions, lanes, daemon, data) is never walked.
pub fn input_stamp(setup: &Setup) -> InputStamp {
    stamp_of(&stamp_inputs(setup))
}

fn stamp_inputs(setup: &Setup) -> Vec<LoaderInput> {
    let mut inputs = loader_inputs(setup);
    let settings_d = setup.agent_dir.join("settings.d");
    if settings_d.is_dir() {
        inputs.push(LoaderInput::Tree(settings_d, 0));
    }
    inputs
}

fn stamp_of(inputs: &[LoaderInput]) -> InputStamp {
    let mut acc = 0u64;
    for input in inputs {
        match input {
            LoaderInput::File(path) => fold_file(&mut acc, path),
            LoaderInput::Tree(dir, depth) => fold_tree(&mut acc, dir, *depth),
        }
    }
    InputStamp(acc)
}

/// Input stamps, one per set of loader inputs, each walked at most once per `ttl` however many callers
/// read it. A read inside the window returns the stamp the last walk took, so an edit reaches the next
/// read after the window, never later. A zero `ttl` walks on every read. The lock is held across the
/// walk, so concurrent readers share one walk.
#[derive(Debug)]
pub struct StampCache {
    ttl: Duration,
    held: Mutex<Vec<HeldStamp>>,
}

/// The stamp of one set of inputs and when its walk ended.
#[derive(Debug)]
struct HeldStamp {
    inputs: Vec<LoaderInput>,
    walked: Instant,
    stamp: InputStamp,
}

impl StampCache {
    /// A cache of its own, for a process other than the daemon (the chat's panel).
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            held: Mutex::new(Vec::new()),
        }
    }

    /// The one cache of this process. The first caller's `ttl` holds for every later one; both daemon
    /// callers pass `daemon.generationStampTtlMs` from the global settings of the daemon's start.
    pub fn shared(ttl: Duration) -> Arc<Self> {
        static SHARED: OnceLock<Arc<StampCache>> = OnceLock::new();
        Arc::clone(SHARED.get_or_init(|| Arc::new(Self::new(ttl))))
    }

    /// The held stamp of `setup`'s inputs while it is younger than the TTL, else a fresh walk of them.
    pub fn stamp(&self, setup: &Setup) -> InputStamp {
        let inputs = stamp_inputs(setup);
        let mut held = self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        held.retain(|entry| entry.walked.elapsed() < self.ttl);
        if let Some(entry) = held.iter().find(|entry| entry.inputs == inputs) {
            return entry.stamp;
        }
        let stamp = stamp_of(&inputs);
        held.push(HeldStamp {
            inputs,
            walked: Instant::now(),
            stamp,
        });
        stamp
    }

    /// Drops the held stamp of `setup`'s inputs when it differs from `stamp`, so the next read walks
    /// again, e.g. after a refresh installed a generation stamped by an earlier walk.
    pub fn reconcile(&self, setup: &Setup, stamp: InputStamp) {
        let inputs = stamp_inputs(setup);
        let mut held = self.held.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        held.retain(|entry| entry.stamp == stamp || entry.inputs != inputs);
    }
}

fn fold_file(acc: &mut u64, path: &Path) {
    fold(acc, path, fs::metadata(path).ok().as_ref());
}

/// The fingerprint of `models.toml` in `agent_dir`, the one input a [`Catalog`] reads from disk.
fn models_stamp(agent_dir: &Path) -> u64 {
    let mut acc = 0u64;
    fold_file(&mut acc, &agent_dir.join(USER_MODELS_FILE));
    acc
}

/// Folds `dir` and its entries, descending `depth` levels below it. A missing directory folds as absent.
fn fold_tree(acc: &mut u64, dir: &Path, depth: u8) {
    let meta = fs::metadata(dir).ok();
    fold(acc, dir, meta.as_ref());
    if let Some(meta) = meta.filter(fs::Metadata::is_dir) {
        walk(acc, dir, &meta, depth);
    }
}

/// Folds the entries of `dir`, whose stat `meta` was taken before this call. Every entry is stat'ed
/// on every walk, so an edit inside a file is seen; only the list of names is reused.
fn walk(acc: &mut u64, dir: &Path, meta: &fs::Metadata, depth: u8) {
    let Some(entries) = listing(dir, meta) else {
        return;
    };
    for path in entries.iter() {
        // fs::metadata follows symlinks, so a linked role or skill dir is descended.
        let meta = fs::metadata(path).ok();
        fold(acc, path, meta.as_ref());
        if let Some(meta) = meta.filter(|meta| depth > 0 && meta.is_dir()) {
            walk(acc, path, &meta, depth - 1);
        }
    }
}

/// The device, inode, mtime and ctime of a directory. An entry added, removed or renamed moves it,
/// and so does a symlink to the directory that now points somewhere else.
type DirKey = (u64, u64, i64, i64, i64, i64);

/// How long a directory's ctime must be past before its listing is kept. A change inside the
/// filesystem's timestamp granularity of the one before it does not move the key.
const SETTLED_SECS: i64 = 2;

/// The paths one directory held when its stat read as the key.
type Listing = (DirKey, Arc<[PathBuf]>);

/// The listings of the directories the stamp walks have read, shared by every walk of this process,
/// so an unmoved directory is not opened and read again.
static LISTINGS: LazyLock<Mutex<HashMap<PathBuf, Listing>>> = LazyLock::new(Mutex::default);

/// The paths in `dir`, or `None` when it cannot be read. `meta` is the stat of `dir` taken before the
/// call, so a change made while the directory is read moves the next walk's key.
fn listing(dir: &Path, meta: &fs::Metadata) -> Option<Arc<[PathBuf]>> {
    let key = (
        meta.dev(),
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    );
    let listings = || {
        LISTINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if let Some((_, entries)) = listings().get(dir).filter(|(held, _)| *held == key) {
        return Some(Arc::clone(entries));
    }
    let mut keep = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .is_ok_and(|now| now.as_secs().cast_signed() - meta.ctime() > SETTLED_SECS);
    let entries: Arc<[PathBuf]> = fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| {
            // A listing cut short by a read error is read again by the next walk.
            keep &= entry.is_ok();
            entry.ok().map(|entry| entry.path())
        })
        .collect();
    if keep {
        listings().insert(dir.to_path_buf(), (key, Arc::clone(&entries)));
    }
    Some(entries)
}

/// Folds one entry's raw path bytes and, when present, its stat kind/len/mtime/ctime (+nsec).
fn fold(acc: &mut u64, path: &Path, meta: Option<&fs::Metadata>) {
    let mut hasher = DefaultHasher::new();
    path.as_os_str().as_encoded_bytes().hash(&mut hasher);
    match meta {
        None => 0u8.hash(&mut hasher),
        Some(m) => {
            1u8.hash(&mut hasher); m.is_dir().hash(&mut hasher); m.len().hash(&mut hasher);
            m.mtime().hash(&mut hasher); m.mtime_nsec().hash(&mut hasher);
            m.ctime().hash(&mut hasher); m.ctime_nsec().hash(&mut hasher);
        }
    }
    *acc = acc.wrapping_add(hasher.finish());
}

/// A settings file that does not load, described for the daemon's one log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenSettings {
    pub file: PathBuf,
    /// The file's mtime, so one change of it is told from the next.
    pub modified: Option<SystemTime>,
    /// One line: the file, the line and column when the error or the file gives them, and the error.
    pub line: String,
}

/// The layer that does not load, when one of `global_file` and `project_file` does not: a parse
/// error, a wrong type or a value out of range. `None` when both load.
pub fn broken_settings(global_file: &Path, project_file: &Path) -> Option<BrokenSettings> {
    let error = frank_settings::load(global_file, project_file, true).err()?;
    let file = if frank_settings::load(global_file, project_file, false).is_ok() {
        project_file
    } else {
        global_file
    };
    let message = format!("{error:#}");
    // A TOML error quotes the source under gutter lines (`|`, `60 | ...`): leave those out.
    let text = message
        .lines()
        .filter(|line| {
            !line.split_once('|').is_some_and(|(gutter, _)| gutter.trim().bytes().all(|b| b.is_ascii_digit()))
        })
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    // A parse error names its position; a wrong type or range names only the key, in backticks.
    let position = if text.contains(" at line ") {
        String::new()
    } else {
        key_position(&message, file)
            .map_or_else(String::new, |(line, column)| format!(" at line {line}, column {column}"))
    };
    Some(BrokenSettings {
        file: file.to_path_buf(),
        modified: fs::metadata(file).and_then(|meta| meta.modified()).ok(),
        line: if text.contains(&*file.to_string_lossy()) {
            format!("{text}{position}")
        } else {
            format!("{}: {text}{position}", file.display())
        },
    })
}

/// The line and column (from 1) of the value of the first key `message` names in backticks that
/// `file` sets on a line of its own, under its `[table]` header or as a dotted key.
fn key_position(message: &str, file: &Path) -> Option<(usize, usize)> {
    let source = fs::read_to_string(file).ok()?;
    message.split('`').skip(1).step_by(2).find_map(|key| {
        let mut table = "";
        source.lines().enumerate().find_map(|(index, line)| {
            let trimmed = line.trim_start();
            if let Some(header) = trimmed.strip_prefix('[') {
                table = header.trim_start_matches('[').split(']').next().unwrap_or_default().trim();
                return None;
            }
            let (name, value) = trimmed.split_once('=')?;
            let name = name.trim();
            let named = if table.is_empty() {
                key == name
            } else {
                key.strip_prefix(table).and_then(|rest| rest.strip_prefix('.')) == Some(name)
            };
            named.then(|| (index + 1, line.len() - value.trim_start().len() + 1))
        })
    })
}

/// `last`, a setup whose settings loaded, moved to `cwd`, a directory of the same project, for a
/// start while a settings file does not load.
pub fn keep_setup(cwd: &Path, last: &Setup) -> Setup {
    let mut setup = Setup {
        // The stamps stay those of the last good read, so the files read as moved until one loads again.
        settings_stamp: last.settings_stamp,
        trust_stamp: last.trust_stamp,
        trust_override: last.trust_override,
        profile_watch: Default::default(),
        kept: KeptReads::default(),
        cwd: cwd.to_path_buf(),
        app: last.app.clone(),
        bash: last.bash.clone(),
        children: last.children,
        agent_dir: last.agent_dir.clone(),
        seed_dir: last.seed_dir.clone(),
        global_file: last.global_file.clone(),
        trusted: last.trusted,
        loaded: last.loaded.clone(),
        global_only: last.global_only.clone(),
        profile_override: last.profile_override.clone(),
        pinned: last.pinned.clone(),
        run_models: last.run_models.clone(),
        kept_providers: last.kept_providers.clone(),
        person_disabled_providers: last.person_disabled_providers.clone(),
        run_off: last.run_off,
    };
    setup.profile_watch = setup.profile_files();
    setup
}

type LastLoaded = Box<dyn Fn(&Path) -> Option<Arc<Setup>> + Send + Sync>;
static LAST_LOADED: OnceLock<LastLoaded> = OnceLock::new();

/// Names this process's owner of the settings that last loaded for a directory's project: the
/// daemon's lane runtime, which polls the files. A process that names none keeps what it read itself.
pub fn publish_last_loaded(source: impl Fn(&Path) -> Option<Arc<Setup>> + Send + Sync + 'static) {
    let _ = LAST_LOADED.set(Box::new(source));
}

/// The published owner's task settings for `own`'s directory, under `own`'s profile and command
/// line values. `None` with no owner, or one that never read the project.
fn last_task_settings(own: &Setup) -> Option<frank_settings::task::TaskSettings> {
    let last = LAST_LOADED.get()?(&own.cwd)?;
    let mut setup = keep_setup(&own.cwd, &last);
    setup.app = own.app.clone();
    setup.profile_override = None;
    setup.pinned = own.pinned.clone();
    setup.run_models = own.run_models.clone();
    setup.run_off = own.run_off;
    setup.override_profile(own.profile_override.clone()).ok()?;
    setup.layer().ok()?;
    Some(setup.loaded.settings.get::<frank_settings::task::TaskSettings>().clone())
}

/// The settings files of `setup` read again now, whatever their stamp, with the selected profile and the run overrides laid over them.
pub fn reread_setup(setup: &Setup) -> Result<Setup> { Ok(reload_settings(setup, None)?.0) }

/// Reads both settings layers again and compares each registry key's rendered value. The new
/// setup is returned only when every key renders.
fn reload_settings(old: &Setup, profile: Option<&str>) -> Result<(Setup, SurfaceResult)> {
    let app = old.app.clone();
    let project_file = old.cwd.join(&app.project_config_dir).join(frank_settings::FILE);
    let settings_stamp = stamp_files(&old.global_file, &project_file);
    let global_only = frank_settings::load(&old.global_file, &project_file, false)?;
    let person_disabled_providers = global_only.settings.disabled_providers.clone();
    // Reload only upgrades trust. A chat already trusted keeps that without reading the store, so a
    // `/trust no` or a bad store cannot revoke it mid-chat. An untrusted chat resolves again, so a
    // `/trust yes` made since the last read applies; a store read error keeps the old untrusted value.
    let (trusted, trust_stamp) = if old.trusted {
        (true, old.trust_stamp)
    } else {
        match crate::runtime::setup::resolve_trust(&app, &old.cwd, &old.agent_dir, &global_only, old.trust_override) {
            Ok(trusted) => (trusted, file_stamp(&old.agent_dir.join(crate::trust::STORE_FILE))),
            Err(_) => (false, old.trust_stamp),
        }
    };
    let loaded = frank_settings::load(&old.global_file, &project_file, trusted)?;
    let seed_dir = frank_settings::assets::seed_dir(&loaded.settings)?;
    let mut new = Setup {
        kept: KeptReads::default(),
        cwd: old.cwd.clone(),
        app,
        bash: old.bash.clone(),
        children: old.children,
        agent_dir: old.agent_dir.clone(),
        seed_dir,
        global_file: old.global_file.clone(),
        settings_stamp,
        trust_stamp,
        trust_override: old.trust_override,
        profile_watch: Watched::default(),
        trusted,
        loaded: Box::new(loaded),
        global_only: Box::new(global_only),
        profile_override: None,
        pinned: profile.map_or_else(|| old.pinned.clone(), |_| None),
        run_models: old.run_models.clone(),
        kept_providers: Vec::new(),
        person_disabled_providers,
        run_off: old.run_off,
    };
    new.profile_watch = new.profile_files();
    new.override_profile(
        profile
            .map(str::to_owned)
            .or_else(|| old.profile_override.clone()),
    )?;
    new.layer()?;
    // A new agent in this process reads the reloaded setup. The credential timeout is process-global,
    // so the reload has to publish it the same way process load does.
    frank_ai::credentials::configure(
        new.global_only
            .settings
            .get::<frank_settings::providers::AccountsSettings>()
            .credential_timeout_secs
            .get(),
    );
    let mut buckets = Buckets::default();
    for meta in frank_settings::registry() {
        let before = frank_settings::value_of(shown(old, meta), &old.app, meta.id)?;
        let after = frank_settings::value_of(shown(&new, meta), &new.app, meta.id)?;
        if before != after {
            buckets.push(meta.apply, meta.id.to_owned());
        }
    }
    Ok((new, buckets.result()))
}

/// The settings layer a key reads from: a project-settable key from the merged layers, any
/// other from the global layer alone.
fn shown<'a>(setup: &'a Setup, meta: &SettingMeta) -> &'a Settings {
    if meta.project_settable {
        &setup.loaded.settings
    } else {
        &setup.global_only.settings
    }
}

fn reload_models(agent_dir: &Path, old: &Arc<Catalog>) -> (Arc<Catalog>, SurfaceResult) {
    match Catalog::load(agent_dir) {
        Ok(new) => {
            let mut buckets = Buckets::default();
            diff_named(
                &mut buckets,
                Apply::NextTurn,
                old.rows(),
                new.rows(),
                |row| row.model.key().to_string(),
            );
            (Arc::new(new), buckets.result())
        }
        Err(error) => (Arc::clone(old), kept(error)),
    }
}

fn reload_accounts(
    setup: &Setup,
    old: &Arc<AccountsFile>,
) -> (Arc<AccountsFile>, SurfaceResult, Vec<String>) {
    let auth_dir = accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
    match accounts::load(&setup.agent_dir, auth_dir) {
        Ok(loaded) => {
            let mut buckets = Buckets::default();
            if loaded.file != **old {
                buckets.push(Apply::NextTurn, "accounts.toml".to_owned());
            }
            (Arc::new(loaded.file), buckets.result(), loaded.warnings)
        }
        Err(error) => (Arc::clone(old), kept(error), Vec::new()),
    }
}

fn reload_seats(
    setup: &Setup,
    old: &Arc<Seats>,
    roots: &[ResourceRoots],
) -> (Arc<Seats>, SurfaceResult) {
    let new = match contribute(setup, roots) {
        Ok(contributed) => Seats::load_with(&setup.role_roots(), &contributed.agents),
        Err(error) => return (Arc::clone(old), kept(format!("{error:#}"))),
    };
    // A seat file that fails to parse drops out of the set. The previous set stays only when that
    // loses a seat name; a broken file that loses none still applies the rest.
    let lost = old
        .seats
        .iter()
        .any(|seat| new.seats.iter().all(|n| n.name != seat.name));
    if !new.diagnostics.is_empty() && lost {
        return (Arc::clone(old), kept(new.diagnostics.join("; ")));
    }
    let mut buckets = Buckets::default();
    diff_named(
        &mut buckets,
        Apply::NextTurn,
        old.seats.as_slice(),
        new.seats.as_slice(),
        |seat| seat.name.clone(),
    );
    (Arc::new(new), buckets.result())
}

/// The skills, templates, playbooks, plugins, warnings and outcome a resource reload yields.
type Resources = (
    Arc<[Skill]>,
    Arc<[PromptTemplate]>,
    Arc<[PlaybookFile]>,
    Arc<[Plugin]>,
    Vec<String>,
    SurfaceResult,
);

/// Skills, prompt templates and playbooks reload together as the `Skills` surface: a failure in
/// any keeps every previous list and its warnings.
fn reload_resources(setup: &Setup, current: &Generation, roots: &[ResourceRoots]) -> Resources {
    match contribute(setup, roots).and_then(|contributed| {
        let loaded = load_resources(setup, &contributed)?;
        Ok((loaded, contributed.plugins))
    }) {
        Ok(((skills, templates, playbooks, warnings), plugins)) => {
            let mut buckets = Buckets::default();
            diff_named(
                &mut buckets,
                Apply::Live,
                &current.skills,
                skills.as_slice(),
                |skill| skill.name.clone(),
            );
            diff_named(
                &mut buckets,
                Apply::Live,
                &current.templates,
                templates.as_slice(),
                |template| template.name.clone(),
            );
            diff_named(
                &mut buckets,
                Apply::Live,
                &current.playbooks,
                playbooks.as_slice(),
                |file| file.name().to_owned(),
            );
            (
                skills.into(),
                templates.into(),
                playbooks.into(),
                plugins.into(),
                warnings,
                buckets.result(),
            )
        }
        Err(error) => (
            Arc::clone(&current.skills),
            Arc::clone(&current.templates),
            Arc::clone(&current.playbooks),
            Arc::clone(&current.plugins),
            current.resource_warnings.clone(),
            kept(format!("{error:#}")),
        ),
    }
}

/// Re-resolves the theme file that the `theme` settings key names. The chat applies a theme edit
/// live from the files, so a look that differs from the held one is reported as live and the new
/// look is held, read. `reload` reloads the settings before the theme, so a changed `theme` key
/// is the name reported here.
fn reload_theme(setup: &Setup, held: &RunLook) -> (RunLook, SurfaceResult) {
    match setup.chat_look().and_then(|new| Ok((new, held.look()?))) {
        Ok((new, old)) => {
            let mut buckets = Buckets::default();
            if new != *old {
                buckets.push(
                    Apply::Live,
                    format!("theme {}", setup.loaded.settings.theme),
                );
            }
            (RunLook::Read(Arc::new(new)), buckets.result())
        }
        Err(error) => (held.clone(), kept(error)),
    }
}

/// The skills, templates, playbooks and warnings a resource load yields.
type Loaded = (
    Vec<Skill>,
    Vec<PromptTemplate>,
    Vec<PlaybookFile>,
    Vec<String>,
);

/// The resource directories the Claude plugins in the settings and the connected extensions
/// supply, each kind in load order, plus the plugins themselves.
struct Contribution {
    skills: Vec<PathBuf>,
    prompts: Vec<PathBuf>,
    agents: Vec<PathBuf>,
    plugins: Vec<Plugin>,
    warnings: Vec<String>,
}

/// Reads the plugin folders the `extensions.claudePlugins` setting names, then the roots the
/// connected extensions advertised. A plugin's `skills/`, `commands/` and `agents/` are resource
/// roots like an extension's; a root that does not exist is one warning and is skipped.
fn contribute(setup: &Setup, roots: &[ResourceRoots]) -> Result<Contribution> {
    let mut out = Contribution {
        skills: Vec::new(),
        prompts: Vec::new(),
        agents: Vec::new(),
        plugins: Vec::new(),
        warnings: Vec::new(),
    };
    let (plugins, diagnostics) = plugins::discover(&setup.plugin_roots()?);
    for line in diagnostics {
        out.warnings.push(format!("warning: {line}"));
    }
    for plugin in &plugins {
        out.skills.extend(plugin.skills.iter().cloned());
        out.prompts.extend(plugin.commands.iter().cloned());
        out.agents.extend(plugin.agents.iter().cloned());
    }
    out.plugins = plugins;
    for roots in roots {
        for (kind, entries) in [
            ("skills", &roots.skills),
            ("prompts", &roots.prompts),
            ("agents", &roots.agents),
        ] {
            for entry in entries {
                let path = PathBuf::from(entry);
                if !path.is_dir() {
                    out.warnings.push(format!(
                        "warning: extension {kind} root {} is not a directory; it is skipped",
                        path.display()
                    ));
                    continue;
                }
                match kind {
                    "skills" => out.skills.push(path),
                    "prompts" => out.prompts.push(path),
                    _ => out.agents.push(path),
                }
            }
        }
    }
    Ok(out)
}

/// The agent directories the Claude plugins in the settings supply, for a caller that lists seats
/// without building a generation.
pub fn plugin_agent_dirs(setup: &Setup) -> Result<Vec<PathBuf>> {
    Ok(contribute(setup, &[])?.agents)
}

fn load_resources(setup: &Setup, contributed: &Contribution) -> Result<Loaded> {
    let mut warnings = contributed.warnings.clone();
    let skills = setup.skills_collecting(&mut warnings, &contributed.skills)?;
    let templates = setup.templates_collecting(&mut warnings, &contributed.prompts)?;
    let playbooks = setup.playbooks_collecting(&mut warnings)?;
    Ok((skills, templates, playbooks, warnings))
}

/// Names each item of `new` that `old` lacks, and marks a change whenever the lists differ, so a
/// removal alone still counts.
fn diff_named<T: PartialEq>(
    buckets: &mut Buckets,
    apply: Apply,
    old: &[T],
    new: &[T],
    name: impl Fn(&T) -> String,
) {
    if old == new {
        return;
    }
    for item in new {
        if !old.contains(item) {
            buckets.push(apply, name(item));
        }
    }
    buckets.mark();
}

/// Changed entries of one surface, split by when they take effect.
#[derive(Default)]
struct Buckets {
    changed: bool,
    live: Vec<String>,
    next_turn: Vec<String>,
    new_agent: Vec<String>,
    new_process: Vec<String>,
}

impl Buckets {
    fn push(&mut self, apply: Apply, name: String) {
        self.changed = true;
        match apply {
            Apply::Live => self.live.push(name),
            Apply::NextTurn => self.next_turn.push(name),
            Apply::NewAgent => self.new_agent.push(name),
            Apply::NewProcess => self.new_process.push(name),
        }
    }

    fn mark(&mut self) {
        self.changed = true;
    }

    fn result(self) -> SurfaceResult {
        if !self.changed {
            return SurfaceResult::Unchanged;
        }
        SurfaceResult::Applied {
            live: self.live,
            next_turn: self.next_turn,
            new_agent: self.new_agent,
            new_process: self.new_process,
        }
    }
}

/// The result for a surface whose file failed to load: the previous value stays.
fn kept(error: impl std::fmt::Display) -> SurfaceResult {
    SurfaceResult::Kept {
        error: format!("{error:#}"),
    }
}

