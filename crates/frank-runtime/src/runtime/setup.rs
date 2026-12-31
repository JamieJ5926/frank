//! The setup a chat or run loads before its first turn: settings, the profile, the agent and project
//! folders, and the gate, session folder, and override files built from them.
use super::*;
use super::chat::carry_todo;
use frank_session::session::ForkCopyGuard;
use crate::judge::open_check;
use frank_settings::bash::BashSettings;
use frank_settings::browser::BrowserSettings;
use frank_settings::computer::ComputerSettings;
use frank_settings::eval::ExtensionsSettings;
use frank_settings::factory::FactorySettings;
use frank_settings::handoff::HandoffSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::secrets::SecretsSettings;
use frank_settings::task::TaskSettings;
use frank_settings::templates::TemplatesSettings;
use frank_settings::tools::ToolsSettings;
use crate::trust::STORE_FILE;
use frank_agent::hooks::discovery::{DISABLED_FILE, HOOKS_DIR};
use frank_ai::catalog::{RELAY_ROWS_FILE, USER_MODELS_FILE};
use frank_fs::session_id::assert_valid_session_id;
use frank_loader::plugins::{self, MANIFEST_FILE};
use frank_loader::profile::{FACTORY_DIR, INSTRUCTIONS_DIR, PROFILE_FILE, PROFILES_DIR};
use frank_loader::seed::TEXTS_DIR;
use frank_mcp::mcp::config::PluginMcp;
use frank_settings::safe;
use frank_theme::chat_theme;
use frank_tool_api::api::ToolHost;
use std::sync::RwLock;
use std::time::SystemTime;
use tokio::sync::mpsc::UnboundedSender;

pub use super::chat::offered_names;
pub use super::setup_providers::load_rules;
pub mod config_check;
pub mod listing;
pub mod profile_snapshot;

/// The role folder a chat runs as. The root agent is customized the same way as any subagent, so
/// a profile's `[models]` row for this name is the chat's own model.
pub const ROOT_ROLE: &str = "root";

/// The no-credential message. `named` is the provider the run's model needs (`--model`, `/model`, the
/// `defaultModel`): its line comes first, with the variable its catalog row names, and the other
/// providers that can sign in follow briefly. `None` (no model names a provider) lists every provider
/// that can sign in, in catalog order. A provider in `disabled` (the person's `disabledProviders`) is
/// switched off: it is never named and never listed. With no other provider to list, the line has no
/// "other providers" tail.
pub fn no_credential(agent_dir: &Path, named: Option<&str>, disabled: &[String]) -> Result<String> {
    let providers = frank_ai::catalog::providers(agent_dir)?;
    let named = named.filter(|id| !disabled.iter().any(|off| off == *id));
    let ids: Vec<&str> = providers
        .iter()
        .filter(|row| row.auth != frank_ai::catalog::AuthKind::None)
        .filter(|row| !disabled.contains(&row.id))
        .map(|row| row.id.as_str())
        .filter(|id| Some(*id) != named)
        .collect();
    let Some(id) = named else {
        return Ok(if ids.is_empty() {
            "no credential: run `frank login <provider>`".to_owned()
        } else {
            format!(
                "no credential: run `frank login <provider>` with one of {}",
                ids.join(", ")
            )
        });
    };
    let env = providers
        .iter()
        .find(|row| row.id == id)
        .and_then(|row| row.credential_env.as_deref());
    let first = match env {
        Some(env) => format!("no credential: run `frank login {id}` or set {env}"),
        None => format!("no credential: run `frank login {id}`"),
    };
    if ids.is_empty() {
        return Ok(first);
    }
    Ok(format!(
        "{first}; other providers: {} (`frank login` lists them)",
        ids.join(", ")
    ))
}

/// The tool filter a run's tools take: the `[tools]` settings with the command line's `--allow`,
/// `--tools` and `--exclude-tools` over them. A check that only asks which tools a run offers needs
/// this alone, not the read scope.
pub fn tool_filter(
    setup: &Setup,
    overrides: &RunOverrides,
) -> Result<Arc<frank_tool_api::dispatch::ToolFilter>> {
    let configured = &setup.loaded.settings.get::<ToolsSettings>();
    // clap splits `--tools a, b` on commas without trimming, so each entry is trimmed here.
    let tools: Vec<String> = match &overrides.tools {
        crate::overrides::ToolSelection::Only(entries) => entries
            .iter()
            .map(|entry| entry.trim().to_owned())
            .collect(),
        _ => Vec::new(),
    };
    let exclude_tools: Vec<String> = overrides
        .exclude_tools
        .iter()
        .map(|entry| entry.trim().to_owned())
        .collect();
    Ok(Arc::new(frank_tool_api::dispatch::ToolFilter::from_settings(
        &configured.allow,
        &configured.deny,
        overrides.allow.clone(),
        &tools,
        &exclude_tools,
    )?))
}

/// The one gate and read scope a run's tools take: the `[tools]` settings with the command line's
/// `--allow` and `--read-root` over them.
pub fn tool_gate(
    setup: &Setup,
    overrides: &RunOverrides,
) -> Result<(Arc<frank_tool_api::dispatch::ToolFilter>, Arc<frank_tool_api::api::ReadScope>)> {
    let configured = &setup.loaded.settings.get::<ToolsSettings>();
    let filter = tool_filter(setup, overrides)?;
    let mut roots = configured.read_roots.clone();
    roots.extend(overrides.read_roots.iter().cloned());
    let scope = frank_tool_api::api::ReadScope::parse(&roots, &setup.cwd)?;
    Ok((filter, Arc::new(scope)))
}

/// The model's context window in tokens, `None` when the row declares none.
pub fn row_window(row: &ModelRow) -> Option<u64> {
    row.model.context_window.map(u64::from).filter(|window| *window > 0)
}

/// The run's inputs that `build_agent`, `frank config show` and `frank prompt dump` all derive
/// first: working directory, app config, agent directory, whether the project is trusted, and the
/// settings it decides. `loaded` is the merged layers when trusted and the global layer alone when
/// not; `global_only` is always the global layer, which `defaultProjectTrust` is read from.
pub struct Setup {
    pub cwd: PathBuf,
    pub app: Box<AppDoc>,
    /// The app document's `[bash]` section, parsed and checked by `host::bash_config::from_section` at
    /// load. The app document is fixed for the process, so a rebuilt setup carries the same value.
    pub bash: frank_machine::host::bash_config::BashConfig,
    /// The app document's `[children]` section, parsed by `supervisor::children_from_doc` at load.
    /// The app document is fixed for the process, so a rebuilt setup carries the same value.
    pub children: frank_mcp::supervisor::ChildrenConfig,
    pub agent_dir: PathBuf,
    /// The seed directory `frank init` copies from, resolved from `init.seedDir` when the setup
    /// was read. A setup that loaded always has one.
    pub seed_dir: PathBuf,
    pub global_file: PathBuf,
    /// The global and project settings files' mtimes, taken before this setup read the two layers,
    /// so a later edit reads as a change.
    pub(crate) settings_stamp: (SystemTime, SystemTime),
    /// The trust store's stamp, taken before trust was resolved.
    pub(crate) trust_stamp: Option<crate::generation::FileStamp>,
    /// The `--approve` or `--no-approve` choice this setup was read under, so a reload resolves trust the same way.
    pub(crate) trust_override: Option<bool>,
    /// The profile files' stamps, taken before this setup read a profile.
    pub(crate) profile_watch: crate::generation::Watched,
    pub trusted: bool,
    pub loaded: Box<Loaded>,
    pub global_only: Box<Loaded>,
    /// The profile this run pinned over `activeProfile`: `--profile`, `FRANK_PROFILE`, a daemon
    /// session's open request or a `/profile` switch. `None` when `activeProfile` decides.
    pub profile_override: Option<String>,
    /// The snapshot a resumed session runs when its recorded profile cannot load. A `/profile`
    /// switch drops it.
    pub pinned: Option<Selected>,
    /// The run's `--models` list, held so every rebuilt setup (a reload, a profile switch) keeps
    /// it over `enabledModels`. `None` when the run gave no `--models`.
    pub run_models: Option<Vec<String>>,
    /// Provider ids kept on for this run while no settings layer sets `enabledProviders`: account rows,
    /// catalog credential env vars, relay rows, and own-login model rows whose credential resolves.
    /// Empty in safe mode.
    pub kept_providers: Vec<String>,
    /// The `disabledProviders` the settings files hold as read, before any preset default adds a
    /// remote provider to `disabled_providers`. A message that says a provider is switched off reads
    /// this list, since `disabled_providers` also holds the preset defaults.
    pub person_disabled_providers: Vec<String>,
    /// The run's `--no-skills`, `--no-prompt-templates`, `--no-themes` and `--no-extensions`, held so
    /// every rebuilt setup keeps them.
    pub run_off: RunOff,
    /// The profile, playbooks and prompt texts read for this setup, each read again when a file it
    /// came from moves.
    pub(crate) kept: crate::generation::KeptReads,
}

/// Where the profile a setup runs under was chosen: this run's ask, the project's `activeProfile`,
/// or the default (the global `activeProfile`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfilePlace {
    Run,
    Project,
    Default,
}

/// The run's resource switches. Each one turns off one kind of thing for the run.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunOff {
    pub skills: bool,
    pub prompt_templates: bool,
    pub themes: bool,
    pub extensions: bool,
    /// A print run that leases no daemon session turns off later delivery of job results: its jobs
    /// die with its process, so a job's start notice says to wait for it. `launch` sets it.
    pub print: bool,
}

/// The project's relative extension roots and its project-scoped hook roots, read from the global layer.
pub(crate) fn project_roots(global_only: &Loaded, cwd: &Path) -> (Vec<String>, Vec<String>) {
    let relative_ts_roots: Vec<String> = global_only
        .settings
        .get::<ExtensionsSettings>()
        .ts_roots
        .iter()
        .filter(|entry| !Path::new(entry).is_absolute())
        .cloned()
        .collect();
    let project_hook_roots: Vec<String> = global_only
        .settings
        .get::<ExtensionsSettings>()
        .hook_roots
        .iter()
        .filter(|entry| {
            resolve_to_cwd(entry, cwd)
                .map(|resolved| resolved.starts_with(cwd))
                .unwrap_or(false)
        })
        .cloned()
        .collect();
    (relative_ts_roots, project_hook_roots)
}

/// Whether the project's files load in a run from `cwd`, decided now from the trust store and the global
/// settings. `read_in` and a settings reload both call it, so a `/trust yes` made after a load applies to the next one.
pub(crate) fn resolve_trust(
    app: &AppDoc,
    cwd: &Path,
    agent_dir: &Path,
    global_only: &Loaded,
    trust_override: Option<bool>,
) -> Result<bool> {
    if safe::active() {
        return Ok(false);
    }
    let (relative_ts_roots, project_hook_roots) = project_roots(global_only, cwd);
    crate::trust::resolve(&ProjectTrust {
        cwd,
        agent_dir,
        config_dir_name: &app.project_config_dir,
        mcp_file: &app.mcp.config_file,
        resource_dirs: &[
            &app.skills.dir_name,
            &app.prompt_templates.dir_name,
            &app.agents_dir_name,
            &app.playbooks_dir_name,
            &global_only.settings.roles_dir,
        ],
        extension_roots: &relative_ts_roots,
        hook_roots: &project_hook_roots,
        trust_override,
        default: global_only.settings.default_project_trust,
    })
}

impl Setup {
    /// Where the session index lives. Both keys that name it are global-layer only.
    pub fn index_location(&self) -> frank_archive::index::Location {
        frank_archive::index::Location::of(&self.agent_dir, &self.global_only.settings)
    }

    /// Where the sessions archive lives. `sessionSearch.archivePath` is global-layer only.
    pub fn sessions_archive_location(&self) -> frank_archive::index::ArchiveLocation {
        frank_archive::index::ArchiveLocation::of(&self.agent_dir, &self.global_only.settings)
    }

    /// The index views this run keeps up to date, from `metrics.enabled` and `sessionSearch.enabled`.
    pub fn index_parts(&self) -> frank_archive::index::Parts {
        frank_archive::index::Parts::of(&self.loaded.settings)
    }

    /// The directory the session walk covers: `flag`, else the session-dir env var (set but empty
    /// is an error naming it), else the `sessionDir` setting (empty counts unset), else the
    /// sessions directory under the agent dir. Explicit values resolve against the cwd.
    pub fn sessions_root(&self, flag: Option<&Path>) -> Result<PathBuf> {
        let flag_text = flag
            .map(|dir| {
                dir.to_str()
                    .with_context(|| format!("session directory {} is not UTF-8", dir.display()))
            })
            .transpose()?;
        let env_value = env::var(&self.app.session_dir_env).ok();
        let env_value =
            frank_config::app::env_path_override(&self.app.session_dir_env, env_value.as_deref())?;
        let explicit = flag_text.or(env_value).or(self
            .loaded
            .settings
            .session_dir
            .as_deref()
            .filter(|value| !value.is_empty()));
        match explicit {
            Some(text) => frank_fs::path_utils::resolve_to_cwd(text, &self.cwd),
            None => Ok(self.agent_dir.join(&self.app.sessions_dir_name)),
        }
    }

    pub fn load(trust_override: Option<bool>) -> Result<Self> {
        // A removed current folder fails this read with a bare io error; name it from PWD, the path the shell still holds.
        let cwd = env::current_dir().map_err(|error| match (error.kind(), env::var_os("PWD")) {
            (std::io::ErrorKind::NotFound, Some(pwd)) => anyhow::anyhow!(
                "the current folder {} no longer exists; cd to an existing folder and run again",
                pwd.to_string_lossy()
            ),
            _ => error.into(),
        })?;
        Self::load_in(cwd, trust_override)
    }

    /// `load`, for the directory `cwd` rather than the process cwd: a daemon opens a session in
    /// the project the client named, and one process holds sessions in many projects.
    pub fn load_in(cwd: PathBuf, trust_override: Option<bool>) -> Result<Self> {
        let setup = Self::load_quiet_in(cwd, trust_override)?;
        setup.finish_start()?;
        Ok(setup)
    }

    /// What `load_in` adds to `load_quiet_in`: the warnings print once and the message hub installs. A daemon
    /// start runs it after `apply_process_settings`, on the setup `generation::load_start_in` gave it.
    pub fn finish_start(&self) -> Result<()> {
        print_warnings_once(&self.loaded.warnings);
        install_hub(&self.loaded.settings, &self.agent_dir, &self.cwd)
    }

    /// Whether a file this setup was read from changed since: a settings file, the trust store or a
    /// profile file. The setup is then older than the files.
    pub fn read_moved(&self) -> bool {
        crate::generation::settings_files_stamp(self) != self.settings_stamp
            || crate::generation::file_stamp(&self.agent_dir.join(STORE_FILE)) != self.trust_stamp
            || !self.profile_watch.unmoved()
    }

    /// `load_in` without printing the warnings or installing the hub. A caller that execs before
    /// it loads in full leaves both to the process it becomes, so each warning prints once.
    pub fn load_quiet_in(cwd: PathBuf, trust_override: Option<bool>) -> Result<Self> {
        let setup = Self::read_in(cwd, trust_override)?;
        Self::apply_process_settings(&setup);
        Ok(setup)
    }

    /// `load_quiet_in` without the process-wide setters. A daemon start reads through here
    /// (`generation::load_start_in`), and so does its reload check, which must leave the running process as it is.
    pub fn read_in(cwd: PathBuf, trust_override: Option<bool>) -> Result<Self> {
        let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
        // Each section's owning module parses it. Reading both here refuses a malformed app document
        // at the run's load, which is where the loader itself refused one while it owned the types.
        let bash = frank_machine::host::bash_config::from_section(&app.bash, &app.text_table)?;
        let children = frank_mcp::supervisor::children_from_doc(&app)?;
        let agent_dir = frank_config::app::process_agent_dir(&app)?;
        let global_file = agent_dir.join(frank_settings::FILE);
        let project_file = cwd.join(&app.project_config_dir).join(frank_settings::FILE);
        let settings_stamp = crate::generation::stamp_files(&global_file, &project_file);
        let global_only = frank_settings::load(&global_file, &project_file, false)?;
        let person_disabled_providers = global_only.settings.disabled_providers.clone();
        let (relative_ts_roots, project_hook_roots) = project_roots(&global_only, &cwd);
        let safe = safe::active();
        let trust_stamp = crate::generation::file_stamp(&agent_dir.join(STORE_FILE));
        let trusted = resolve_trust(&app, &cwd, &agent_dir, &global_only, trust_override)?;
        // An untrusted project adds no layer, so the global-only load is the whole load. A trusted one
        // merges the project layer over the global layers already read, so no `!command` runs twice.
        let mut loaded = if trusted {
            frank_settings::load_over_global(&global_file, &global_only, &project_file)?
        } else {
            global_only.clone()
        };
        // A project file the run does not read is said once, with the other warnings: the chat's start,
        // `frank config show` and `frank doctor` all print them.
        if !trusted && !safe && project_file.is_file() {
            loaded.warnings.push(format!(
                "{} is not applied: {} is not trusted, so the run reads the global settings alone. `/trust yes` in the chat trusts it, and `--approve` trusts one run",
                project_file.display(),
                cwd.display()
            ));
        }
        if !trusted
            && !safe
            && cwd.join(&app.project_config_dir).is_dir()
            && cwd.join(HOOKS_DIR).is_dir()
        {
            loaded.warnings.push(format!(
                "{} is not run: {} is not trusted, so the run takes no hook from it. `/trust yes` in the chat trusts it, and `--approve` trusts one run",
                cwd.join(HOOKS_DIR).display(),
                cwd.display()
            ));
        }
        if !trusted && !safe {
            for root in &project_hook_roots {
                if let Ok(path) = resolve_to_cwd(root, &cwd)
                    && path.is_dir()
                {
                    loaded.warnings.push(format!(
                        "{} is not run: {} is not trusted, so the run takes no hook from it. `/trust yes` in the chat trusts it, and `--approve` trusts one run",
                        path.display(),
                        cwd.display()
                    ));
                }
            }
        }
        if !trusted && !safe {
            for root in &relative_ts_roots {
                let path = cwd.join(root);
                if path.is_dir() {
                    loaded.warnings.push(format!(
                        "{} is not loaded: {} is not trusted, so the run loads no extension from it. `/trust yes` in the chat trusts it, and `--approve` trusts one run",
                        path.display(),
                        cwd.display()
                    ));
                }
            }
        }
        // Every profile, skill and playbook read resolves the seed from these settings, so a seed that
        // does not resolve fails the load here, not in the middle of a run.
        let seed_dir = frank_settings::assets::seed_dir(&loaded.settings)?;
        frank_loader::seed::seed_if_unseeded(
            &seed_dir,
            &agent_dir,
            &loaded.settings.roles_dir,
            &app.agents_dir_name,
        )
        .with_context(|| {
            format!(
                "seed {} into {}",
                seed_dir.display(),
                agent_dir.display()
            )
        })?;
        let mut setup = Self {
            cwd,
            app: Box::new(app),
            bash,
            children,
            agent_dir,
            seed_dir,
            global_file,
            settings_stamp,
            trust_stamp,
            trust_override,
            profile_watch: Default::default(),
            trusted,
            loaded: Box::new(loaded),
            global_only: Box::new(global_only),
            profile_override: None,
            pinned: None,
            run_models: None,
            kept_providers: Vec::new(),
            person_disabled_providers,
            run_off: RunOff::default(),
            kept: Default::default(),
        };
        setup.profile_watch = setup.profile_files();
        setup.override_profile(frank_settings::profile_override())?;
        setup.layer()?;
        frank_settings::model_sets::check(
            &setup.loaded.settings,
            &setup.agent_dir,
            &setup.role_roots(),
        )?;
        Ok(setup)
    }

    /// Publishes a loaded setup's settings to the process-wide setters: the OAuth refresh and usage timeouts, the
    /// login and ship machines, the credential timeout, the RPC limits and the tool process tree cap. `load_quiet_in` calls it; a daemon start
    /// calls it once it has read its setup, and a reload check never does.
    pub fn apply_process_settings(setup: &Self) {
        frank_tools::limit_tool_trees(
            setup
                .global_only
                .settings
                .get::<frank_settings::lanes::LanesSettings>()
                .max_tool_trees,
        );
        let session = setup
            .global_only
            .settings
            .get::<frank_settings::session::SessionSettings>();
        frank_settings::session::publish_parse_limits(
            session.parse_min_bytes,
            session.parse_max_workers,
        );
        frank_settings::session::publish_claim_lease_wait_secs(session.claim_lease_wait_secs);
        let login = setup
            .global_only
            .settings
            .get::<frank_settings::panel::LoginSettings>();
        frank_ai::oauth::refresh::configure(frank_ai::oauth::refresh::RefreshLimits {
            request: std::time::Duration::from_secs(login.refresh_request_secs),
            lock_wait: std::time::Duration::from_secs(login.refresh_lock_wait_secs),
            lock_stale: std::time::Duration::from_secs(login.refresh_lock_stale_secs),
            lock_poll: std::time::Duration::from_millis(login.refresh_lock_poll_ms),
        });
        let daemon = setup
            .global_only
            .settings
            .get::<frank_settings::daemon::DaemonSettings>();
        let daemon_dir = frank_fs::path_utils::resolve_under(
            &setup.agent_dir,
            &daemon.dir,
            "daemon",
            "daemon.dir",
        )
        .unwrap_or_else(|_| setup.agent_dir.join("daemon"));
        frank_tools::limit_walks(
            setup
                .global_only
                .settings
                .get::<ToolsSettings>()
                .walk_concurrency,
        );
        frank_archive::accounts::login_ship::configure(
            setup
                .global_only
                .settings
                .get::<frank_settings::remote::MachinesSettings>()
                .list(),
            &daemon_dir,
            std::time::Duration::from_secs(
                setup
                    .global_only
                    .settings
                    .get::<frank_settings::lanes::LanesSettings>()
                    .call_timeout_secs,
            ),
            setup
                .global_only
                .settings
                .get::<frank_settings::rpc::RpcSettings>()
                .reply_max_bytes,
        );
        frank_ai::credentials::configure(
            setup
                .global_only
                .settings
                .get::<frank_settings::providers::AccountsSettings>()
                .credential_timeout_secs
                .get(),
        );
        frank_ai::credentials::install_key_store(frank_config::keychain::read_provider_key);
        frank_ai::oauth::usage::configure(std::time::Duration::from_secs(
            setup
                .global_only
                .settings
                .get::<frank_settings::providers::AccountsSettings>()
                .usage_timeout_secs
                .get(),
        ));
        crate::rpc_port::publish_record_max_bytes(
            setup
                .global_only
                .settings
                .get::<frank_settings::rpc::RpcSettings>()
                .record_max_bytes,
        );
        crate::rpc_port::publish_call_timeout_secs(
            setup
                .global_only
                .settings
                .get::<frank_settings::rpc::RpcSettings>()
                .call_timeout_secs,
        );
    }

    /// Pins this setup to profile `name` for the run, over `activeProfile` in every layer. `None`
    /// leaves the setup as it is. The pin is held here, not in a file, so `/settings` never writes it
    /// back, and a lane spawned from this setup carries it. Every step that reshapes a `Setup` works
    /// in place: the daemon opens a chat on a thread whose stack has little margin, and a by-value
    /// `Setup` costs a full copy per hop in a debug build. The profile's `[settings]` reach `loaded`
    /// only through `layer`, so the pin applies them itself; without it a daemon-opened run keeps the
    /// default `defaultTools`.
    pub fn override_profile(&mut self, name: Option<String>) -> Result<()> {
        if let Some(name) = name.filter(|_| !safe::active()) {
            self.loaded.settings.active_profile.clone_from(&name);
            self.profile_override = Some(name);
            self.layer()?;
        }
        Ok(())
    }

    /// Applies the run's `--models`, `--no-context-files` and resource switches to this setup, so a
    /// daemon-carried run keeps them. `enabled_models` replaces `enabledModels` for the run and is held
    /// in `run_models`; `run_off` is held the same way. `layer` reapplies both after every rebuild.
    /// `no_context_files` makes every context-file lookup return nothing.
    pub fn override_run(&mut self, overrides: &RunOverrides) {
        if overrides.enabled_models.is_some() {
            self.run_models.clone_from(&overrides.enabled_models);
        }
        if overrides.no_context_files {
            self.app.no_context_files = true;
        }
        self.run_off.skills |= overrides.no_skills;
        self.run_off.prompt_templates |= overrides.no_prompt_templates;
        self.run_off.themes |= overrides.no_themes;
        self.run_off.extensions |= overrides.no_extensions;
        self.apply_run_models();
        self.apply_run_off();
    }

    fn apply_run_models(&mut self) {
        if let Some(models) = &self.run_models {
            self.loaded.settings.enabled_models.clone_from(models);
        }
    }

    /// `--no-extensions` turns `extensions.ts` off. It is set on the merged layer a run uses, after
    /// `--theme`, so it keeps the last word. `--no-themes` is read by `chat_look`, not here: a user
    /// file named `default` must not replace the built-in look.
    fn apply_run_off(&mut self) {
        if self.run_off.extensions {
            self.loaded.settings.get_mut::<ExtensionsSettings>().ts = false;
        }
    }

    /// The chat look this run draws: `resolve_run_chat`, so the built-in default under `--no-themes`,
    /// else the `theme` key, resolved through `theme_name()`.
    pub fn chat_look(&self) -> Result<frank_theme::chat_theme::Look> {
        frank_theme::chat_theme::resolve_run_chat(
            self.loaded.settings.theme_name(),
            self.run_off.themes,
            &self.agent_dir,
        )
    }

    /// Lays the selected profile's `[settings]` over both layers, then the run's `--config` and
    /// `--theme` overrides over the profile. The safe floor reads no profile.
    pub fn layer(&mut self) -> Result<()> {
        if !safe::active() {
            let patches = self.selected_profile().profile.settings;
            let active = self.loaded.settings.active_profile.clone();
            let under_project = self.profile_place() == ProfilePlace::Default;
            self.loaded.apply_profile(&patches, under_project)?;
            self.loaded.settings.active_profile = active;
            self.global_only.apply_profile(&patches, false)?;
        }
        frank_settings::apply_run_overrides(&mut self.loaded, &mut self.global_only)?;
        self.apply_run_models();
        self.apply_run_off();
        // After the profile merge, which rebuilds settings from the layer table, and after accounts
        // load so the kept providers from `accounts::kept_provider_ids` (account rows, catalog
        // credential env var, relay row, own-login credential that resolves) are known. The safe
        // floor ignores settings files, so it cannot turn a provider on; leave its shipped providers
        // routable.
        if !safe::active() {
            let kept = frank_archive::accounts::kept_provider_ids(
                &self.agent_dir,
                frank_archive::accounts::auth_dir(
                    self.global_only.settings.auth_dir.as_deref(),
                ),
            )?;
            self.loaded.warnings.extend(kept.warnings);
            let providers = kept.ids;
            self.kept_providers = providers.clone();
            let loaded_explicit = self.loaded.origin("enabledProviders").is_some();
            frank_settings::apply_preset_defaults_keeping(
                &self.agent_dir,
                &mut self.loaded.settings,
                loaded_explicit,
                &providers,
            )?;
            let global_explicit = self.global_only.origin("enabledProviders").is_some();
            frank_settings::apply_preset_defaults_keeping(
                &self.agent_dir,
                &mut self.global_only.settings,
                global_explicit,
                &providers,
            )?;
        }
        Ok(())
    }

    /// The seed directory `frank init` copies from, resolved from `init.seedDir` when the setup was read.
    pub fn seed(&self) -> &Path {
        &self.seed_dir
    }

    /// The profiles the agent directory and the seed offer: the base instruction set and every
    /// `profiles/<name>/` folder. The safe floor offers only the seed.
    pub fn profiles(&self) -> Profiles {
        let seed = self.seed();
        if safe::active() {
            return Profiles::seed(seed);
        }
        Profiles::load(&self.agent_dir, seed)
    }

    /// The profile the settings select: `activeProfile`, `default` when unset, with the loader's
    /// fallback diagnostic when the name has no folder. The safe floor selects its own profile, and
    /// a resumed session whose recorded profile cannot load selects its snapshot.
    pub fn selected_profile(&self) -> Selected {
        if let Some(selected) = safe::selected(self.seed()).or_else(|| self.pinned.clone()) {
            return selected;
        }
        let mut selected = self.active_profile();
        if self.profile_place() == ProfilePlace::Default {
            // A project's own `modelRoles` row decides its role's model, so the default profile's row
            // for that role steps aside, as it does when no setup is chosen.
            let project = self.loaded.project_origin();
            selected.profile.models.retain(|role, _| {
                self.loaded
                    .origin(&format!("modelRoles.{role}"))
                    .is_none_or(|origin| Some(origin) != project)
            });
        }
        selected
    }

    /// Where the profile this setup runs under was chosen: this run's pin, the project's
    /// `activeProfile`, else the default.
    pub fn profile_place(&self) -> ProfilePlace {
        if self.profile_override.is_some() {
            return ProfilePlace::Run;
        }
        match (self.loaded.origin("activeProfile"), self.loaded.project_origin()) {
            (Some(origin), Some(project)) if origin == project => ProfilePlace::Project,
            _ => ProfilePlace::Default,
        }
    }

    /// The `activeProfile` selection, kept until a file the load read moves.
    fn active_profile(&self) -> Selected {
        let name = &self.loaded.settings.active_profile;
        let factory = self.loaded.settings.get::<FactorySettings>().enabled;
        // The safe floor reads the seed alone and never reaches here through `selected_profile`. The factory
        // folder is one of the selection's playbook folders, so `factory.enabled` is part of the key: a
        // profile kept under the other setting would keep the wrong folder. A profile folder name has no `/`.
        let key = (
            self.agent_dir.clone(),
            self.seed().to_path_buf(),
            format!("{name}/factory={factory}"),
        );
        if let Some(selected) = self.kept.profile.get(&key) {
            return selected;
        }
        let watched = self.profile_files();
        let selected = self.profiles().select_with_factory(name, factory);
        self.kept.profile.keep(key, watched, selected.clone());
        selected
    }

    /// Every file and directory a profile load reads: in the seed's and the agent directory's
    /// `profiles/`, each folder's `profile.toml` and instruction files, and the agent's base
    /// instruction files. The seed's base instructions sit under its `profiles/base/`. Also the
    /// agent's `playbooks/` and `base/playbooks/`, which a selection keeps only when they exist.
    pub(crate) fn profile_files(&self) -> crate::generation::Watched {
        let mut watched = crate::generation::Watched::default();
        for root in [self.seed(), &self.agent_dir] {
            for folder in watched.listing(&root.join(PROFILES_DIR)) {
                watched.path(folder.join(PROFILE_FILE));
                watched.listing(&folder.join(INSTRUCTIONS_DIR));
            }
        }
        watched.listing(&self.agent_dir.join(BASE_DIR).join(INSTRUCTIONS_DIR));
        watched.path(self.agent_dir.join(PLAYBOOKS_DIR));
        watched.path(self.agent_dir.join(BASE_DIR).join(PLAYBOOKS_DIR));
        watched
    }

    /// The shipped prompt texts, kept until a file under the agent directory's or the seed's `texts/`
    /// moves. A failed load is not kept.
    pub fn prompt_texts(&self) -> Result<Arc<crate::prompt::PromptTexts>> {
        let key = (self.agent_dir.clone(), self.seed().to_path_buf());
        if let Some(texts) = self.kept.texts.get(&key) {
            return Ok(texts);
        }
        let mut watched = crate::generation::Watched::default();
        watched.listing(&self.agent_dir.join(TEXTS_DIR));
        watched.listing(&self.seed().join(TEXTS_DIR));
        let texts = Arc::new(crate::prompt::PromptTexts::load(&self.agent_dir, self.seed())?);
        self.kept.texts.keep(key, watched, Arc::clone(&texts));
        Ok(texts)
    }

    /// The model a safe run starts on when no `--model` or settings default names one: the first
    /// login account's default model (`safe::login_model`). `None` on a normal run, which never
    /// reads the accounts for this.
    pub fn login_model(
        &self,
        accounts: &frank_ai::accounts::AccountsFile,
        rows: &[ModelRow],
        disabled: &[String],
    ) -> Result<Option<ModelRow>> {
        if !safe::active() {
            return Ok(None);
        }
        let providers = frank_ai::catalog::providers(&self.agent_dir)?;
        Ok(safe::login_model(
            &accounts.accounts,
            &providers,
            rows,
            disabled,
        ))
    }

    /// The hosts this run's tools reach the pieces beside them through: `browser.sessionEnabled` off
    /// mounts no browser host, and an empty `computer.driverPath` mounts none for the `computer_*`
    /// tools.
    pub fn handles(&self) -> frank_tool_api::api::Handles {
        let mut handles = frank_tool_api::api::Handles::default();
        if self
            .loaded
            .settings
            .get::<BrowserSettings>()
            .session_enabled
        {
            let browser = self.loaded.settings.get::<BrowserSettings>();
            let secs = std::time::Duration::from_secs;
            handles.put(Arc::new(frank_browser::BrowserHost::with_chrome_path(
                frank_browser::NavigationPolicy::default(),
                self.global_only
                    .settings
                    .get::<BrowserSettings>()
                    .chrome_path
                    .as_ref()
                    .map(PathBuf::from),
                browser.cdp_queue_depth,
                browser.cdp_frame_max_bytes,
                frank_browser::CdpTimeouts {
                    launch: secs(browser.launch_timeout_secs),
                    version: secs(browser.version_timeout_secs),
                    call: secs(browser.call_timeout_secs),
                    startup: secs(browser.startup_timeout_secs),
                },
            )));
        }
        let computer = self.global_only.settings.get::<ComputerSettings>();
        if !computer.driver_path.is_empty() {
            handles.put(Arc::new(frank_computer::ComputerHost::new(
                &computer.driver_path,
                frank_computer::host::ComputerTimeouts {
                    call: std::time::Duration::from_secs(computer.call_timeout_secs),
                },
            )));
        }
        handles
    }

    /// The tool definitions for `names`, built with this run's cwd, limits, bash config, scratch
    /// directory and `host`. `skill_catalog` is the seat's resolvable skills, `None` for the root. `jobs` is the registry to share, or `None` for a fresh one. `subagents`
    /// backs the `task` tool; `depth` is the depth of the agent they belong to. `root_session_id` resolves `local://`. A child
    /// passes the root session id, not its own. `jobs_journal` is the file a fresh registry is
    /// journaled to, or `None` for one that dies with its process. Those arguments are the separate
    /// inputs of one run, and a struct for them would only move the list. `write` is the lane's commit gate and the seat's write scope.
    /// A lane's jobs stop at its run's end when its names have no `yield`, and a print run's with its process. Returns the built definitions and the shared jobs registry.
    #[allow(clippy::too_many_arguments)]
    pub fn definitions(
        &self,
        names: &[ToolName],
        host: &ToolHost<crate::lane_host::SessionServices>,
        subagents: Option<Rc<frank_tools_lanes::tools::task::Subagents>>,
        depth: u16,
        jobs: Option<&Arc<frank_tools::jobs::Jobs>>,
        output: Option<&frank_tools_lanes::tools::yield_tool::OutputSchema>,
        last_assistant: &frank_tools_lanes::tools::yield_tool::LastAssistantText,
        landed_base: Option<String>,
        claim_repos: Vec<PathBuf>,
        result_openers: &[String],
        root_session_id: &str,
        jobs_journal: Option<&Path>,
        write: crate::write_scope::WriteGate,
        catalog: Option<&crate::generation::Catalog>,
        skill_catalog: Option<Arc<[frank_loader::skills::Skill]>>,
        rules: Arc<[frank_loader::rules::RuleFile]>,
    ) -> Result<(Vec<frank_tool_api::api::ToolDefinition>, Arc<frank_tools::jobs::Jobs>)> {
        let daemon_env = super::chat::daemon_socket_env(self);
        let mut bash = bash_config_for_settings(
            &self.bash,
            self.loaded.settings.shell_path.as_deref(),
            self.loaded.settings.get::<BashSettings>(),
            self.loaded
                .settings
                .get::<frank_settings::pretty::PrettySettings>(),
            &self.app.agent_dir_env,
            &daemon_env,
        )?;
        let active = host.filter.apply(names, crate::tool_table::catalog());
        bash.interceptor_patterns.retain(|(tool, _)| {
            crate::tool_table::lookup(tool).is_some_and(|name| active.contains(&name))
        });
        // A run's tools open their judges with `fast_mode` off, as the setup's judge models do.
        let run_config = crate::tool_table::RunConfig::new(
            self.loaded.settings.clone(),
            self.global_only.settings.clone(),
            bash.clone(),
            super::chat::stream_options(&self.loaded.settings, false, None), &self.cwd,
        )?;
        let scratch_dir = self.agent_dir.join("scratch");
        // Empty localDir is local/<root session id> under scratch. Children share the root id.
        let local_root =
            frank_tools::addr::resolve_root(&self.app.local_dir, &scratch_dir, root_session_id);
        let skills_dir = self.agent_dir.join(&self.app.skills.dir_name);
        let settings = self.loaded.settings.get::<BashSettings>();
        let threshold = settings.async_threshold_secs;
        ensure!(
            threshold.is_finite() && threshold >= 0.0,
            "bash.asyncThresholdSecs must be a finite number of seconds or more"
        );
        ensure!(
            settings.job_poll_interval_ms >= 1,
            "bash.jobPollIntervalMs must be at least 1"
        );
        ensure!(
            settings.adopted_poll_ms >= 1,
            "bash.adoptedPollMs must be at least 1"
        );
        ensure!(
            settings.adopted_reap_grace_ms >= 1,
            "bash.adoptedReapGraceMs must be at least 1"
        );
        for (key, secs) in [
            ("bash.jobCancelSettleSecs", settings.job_cancel_settle_secs),
            ("bash.jobWaitDefaultSecs", settings.job_wait_default_secs),
            ("bash.jobWaitMaxSecs", settings.job_wait_max_secs),
        ] {
            ensure!(
                secs.is_finite() && secs >= 0.0,
                "{key} must be a finite number of seconds or more"
            );
        }
        ensure!(
            settings.job_wait_default_secs <= settings.job_wait_max_secs,
            "bash.jobWaitDefaultSecs must not exceed bash.jobWaitMaxSecs"
        );
        ensure!(
            settings.default_timeout_secs.is_finite()
                && settings.default_timeout_secs >= 0.0
                && settings.default_timeout_secs <= self.bash.max_timeout_secs,
            "bash.defaultTimeoutSecs must be a finite number of seconds from 0 to [bash] maxTimeoutSecs"
        );
        let capture_dir = if self.bash.job_capture_dir.as_os_str().is_empty() {
            scratch_dir.join("jobs")
        } else {
            self.bash.job_capture_dir.clone()
        };
        let config = frank_tools::jobs::JobsConfig {
            max_jobs: settings.max_jobs,
            max_lines: self.app.tools.max_lines,
            output_max_bytes: settings.job_output_max_bytes,
            poll_interval_ms: settings.job_poll_interval_ms,
            adopted_poll_ms: settings.adopted_poll_ms,
            adopted_reap_grace_ms: settings.adopted_reap_grace_ms,
            cancel_settle_secs: settings.job_cancel_settle_secs,
            wait_default_secs: settings.job_wait_default_secs,
            wait_max_secs: settings.job_wait_max_secs,
            kill_grace_ms: settings.kill_grace_ms,
            default_timeout_secs: settings.default_timeout_secs,
            proc_headroom: settings.proc_headroom,
            tool_nice: self.loaded.settings.get::<LanesSettings>().tool_nice,
            capture_dir,
            capture_extension: self.bash.job_capture_extension.clone(),
            owner: self.agent_dir.clone(),
        };
        let jobs = match jobs {
            Some(existing) => Arc::clone(existing),
            None => match jobs_journal {
                Some(journal) => {
                    frank_tools::jobs::Jobs::with_journal(config, journal.to_path_buf())
                }
                None => frank_tools::jobs::Jobs::new(config),
            },
        };
        let limits = self.app.tools.for_window(
            host.window,
            self.loaded.settings.tool_result_context_permille,
            self.app.compaction.chars_per_token,
        );
        let sandbox = crate::write_scope::bash_sandbox(
            write.scratch_root.as_deref(),
            write.seat_scope,
            write.lane_can_write.is_some(),
            // A `project` run's bash listens and connects on loopback, so a checker can serve and curl a port.
            write.loopback || write.project,
            write.result_check_box,
            &self.loaded.settings,
            &self.cwd,
            write.lane_folder.as_deref(),
        )?
        .with_kept(&write.kept);
        // A `project` or `always-ask` run's sandbox keeps the release, so an approved call may leave the box; a box that
        // is off has nothing to leave.
        let sandbox = if write.project && sandbox.mode() != frank_sandbox::SandboxMode::Off {
            sandbox.with_released(host.services.released.clone())
        } else {
            sandbox
        }
        .with_write_limit(host.services.write_limit.clone());
        let judge = self.loaded.settings.get::<JudgeSettings>();
        let report_check = match open_check(
            judge,
            catalog,
            &self.agent_dir,
            &self.global_only.settings.disabled_providers,
            self.loaded.settings.get::<SecretsSettings>(),
            &self.cwd,
        ) {
            Ok(check) => check.map(|check| frank_tools_lanes::tools::yield_tool::ReportCheck {
                judge: Arc::new(check),
                threshold: judge.threshold,
                excerpt_chars: judge.excerpt_chars,
                lexical_coverage: judge.lexical_coverage,
                max_state_chars: judge.max_state_chars,
            }),
            Err(error) => {
                // Every build asks again (one per lane, chat and print run); the once-per-process
                // print keeps the same reason to one line.
                print_warnings_once(&[format!("frank: the yield report check is off: {error:#}")]);
                None
            }
        };
        let task_settings = self.loaded.settings.get::<TaskSettings>();
        // A seat's `skill://` reads resolve within its own catalog; the root (no seat) sees every loaded skill.
        let skills: Arc<[frank_loader::skills::Skill]> = match skill_catalog {
            Some(catalog) => catalog,
            None => self.skills_collecting(&mut Vec::new(), &[])?.into(),
        };
        let playbooks: Arc<[frank_loader::playbook::PlaybookFile]> =
            self.playbooks_collecting(&mut Vec::new())?.into();
        let run_host = ToolHost {
            branch: host.branch.clone(),
            window: host.window,
            images: host.images,
            filter: Arc::clone(&host.filter),
            read_scope: Arc::clone(&host.read_scope),
            history: host.history.clone(),
            handles: host.handles.clone(),
            services: crate::lane_host::RunServices {
                subagents,
                skills,
                playbooks,
                rules,
                agent_dir_env: self.app.agent_dir_env.clone(),
                msg: host.services.msg.clone(),
                ask: host.services.ask.clone(),
                answers: Arc::clone(&host.services.answers),
                board: host.services.board.clone(),
                session: host.services.session.clone(),
                jobs: Arc::clone(&jobs),
                devices: Rc::clone(&host.services.devices),
                output: output.cloned(),
                last_assistant: last_assistant.clone(),
                yield_limits: frank_tools_lanes::tools::yield_tool::YieldLimits {
                    schema_retries: task_settings.schema_retries,
                    empty_result_retries: task_settings.empty_result_retries,
                    claim_retries: task_settings.claim_retries,
                    result_retries: task_settings.result_retries,
                    check_retries: judge.check_retries,
                },
                report_check,
                result_openers: result_openers.to_vec(),
                todo: host.services.todo.clone(),
                conflicts: Arc::clone(&host.services.conflicts),
                shell: host.services.shell.clone(),
            },
        };
        let tool_settings = self.loaded.settings.get::<ToolsSettings>();
        let lazy = host.services.devices.deferred(&tool_settings.lazy, &tool_settings.lane_lazy);
        let env = frank_tool_api::api::ToolEnv {
            cwd: &self.cwd,
            limits,
            scratch_dir: &scratch_dir,
            depth,
            lazy: &lazy,
            async_threshold_secs: if write.lane_can_write.is_some() { 0.0 } else { threshold },
            jobs_active: names.contains(&frank_tools::jobs::NAME)
                && host.filter.allows(frank_tools::jobs::NAME, crate::tool_table::catalog()),
            offers_task: names.contains(&frank_tools_lanes::tools::task::NAME)
                && host.filter.allows(frank_tools_lanes::tools::task::NAME, crate::tool_table::catalog()),
            offers_hub: names.contains(&frank_tools_lanes::tools::hub::NAME)
                && host.filter.allows(frank_tools_lanes::tools::hub::NAME, crate::tool_table::catalog()),
            lane_without_yield: (write.lane_can_write.is_some()
                && !names.contains(&frank_tools_lanes::tools::yield_tool::NAME))
                || self.run_off.print,
            gate_handoff: write.gate_handoff, can_write: write.lane_can_write.unwrap_or(true), // a chat outside a lane has no shell refusal
            lander: &self.loaded.settings.get::<TaskSettings>().land_script,
            car_gated: self.loaded.settings.get::<TaskSettings>().car_gated,
            landed_base,
            trunk: frank_settings::land::trunk_ref(&self.loaded.settings),
            start_head: write.start_head,
            claim_repos,
            agent_dir: &self.agent_dir,
            local_root: &local_root,
            skills_dir: &skills_dir,
            text: &self.app.text_table,
            sandbox: &sandbox,
            config: &run_config,
            host: &run_host,
        };
        let mut definitions = crate::tool_table::active_definitions(names, &env)?;
        // A lane's tools list is fixed for its life, so it gets no tool that adds a schema to it.
        if host.services.devices.drops_loader() {
            definitions.retain(|definition| {
                definition.tool.definition().name != frank_tools::load_tools::NAME
            });
        }
        Ok((definitions, jobs))
    }

    /// The spill directory `read` opens `artifact://` handles from, and where MCP spills go.
    pub fn spill_dir(&self) -> PathBuf {
        let config = frank_tool_api::spill::SpillConfig {
            spill_dir: self.bash.spill_dir.clone(),
            spill_file_prefix: self.bash.spill_file_prefix.clone(),
            spill_file_extension: self.bash.spill_file_extension.clone(),
            spill_max_bytes: self.bash.spill_max_bytes,
            spill_max_total_bytes: self.bash.spill_max_total_bytes,
            spill_retain_secs: self.bash.spill_retain_secs,
            spill_protect_secs: self.bash.spill_protect_secs,
        };
        frank_tool_api::spill::spill_dir(&config, &self.agent_dir.join("scratch"))
    }

    /// The project's config directory, present only when the project is trusted.
    pub fn project_config(&self) -> Option<PathBuf> {
        self.trusted
            .then(|| self.cwd.join(&self.app.project_config_dir))
    }

    /// The docs pages the prompt embeds, in path order: the `docs` list when given (a seat's
    /// `prompt_docs`), else the `promptDocs` setting. Each diagnostic is pushed to `warnings`.
    pub fn doc_pages(
        &self,
        docs: Option<&[String]>,
        warnings: &mut Vec<String>,
    ) -> Option<Vec<&'static str>> {
        let names = docs.unwrap_or(&self.loaded.settings.prompt_docs);
        let (pages, unknown) = crate::prompt::select_doc_pages(names);
        for name in unknown {
            warnings.push(format!(
                "warning: promptDocs entry \"{name}\" is not a docs page"
            ));
        }
        (!pages.is_empty()).then_some(pages)
    }

    /// The skills the prompt lists, with each warning pushed to `warnings`. `contributed` holds the
    /// directories an extension or a Claude plugin supplies, which load last, so a skill the run's
    /// own settings name shadows one of the same name. Fails when a `skills` entry cannot be
    /// resolved, such as `~` without a home directory.
    pub fn skills_collecting(
        &self,
        warnings: &mut Vec<String>,
        contributed: &[PathBuf],
    ) -> Result<Vec<Skill>> {
        if self.run_off.skills {
            return Ok(Vec::new());
        }
        let extra = self.extra_paths("skills", &self.loaded.settings.skills)?;
        Ok(load_skills(
            &self.app,
            &self.agent_dir,
            self.seed(),
            self.project_config().as_deref(),
            &extra,
            &self.selected_profile().skill_dirs,
            contributed,
            warnings,
        ))
    }

    /// The prompt templates the chat expands. Each warning is pushed to `warnings`, not printed.
    /// Fails when a `prompts` entry or the commands directory cannot be resolved.
    pub fn templates_collecting(
        &self,
        warnings: &mut Vec<String>,
        contributed: &[PathBuf],
    ) -> Result<Vec<PromptTemplate>> {
        if self.run_off.prompt_templates {
            return Ok(Vec::new());
        }
        let extra = self.extra_paths("prompts", &self.loaded.settings.prompts)?;
        let commands = self.extra_paths(
            "templates.commandsDir",
            std::slice::from_ref(&self.loaded.settings.get::<TemplatesSettings>().commands_dir),
        )?;
        Ok(load_templates(
            &self.app,
            &self.agent_dir,
            self.project_config().as_deref(),
            &extra,
            commands.first().map(PathBuf::as_path),
            contributed,
            warnings,
        ))
    }

    /// The Claude plugin directories the `extensions.claudePlugins` setting names, resolved against
    /// the layer file that set the key, as the other extra paths are.
    pub fn plugin_roots(&self) -> Result<Vec<PathBuf>> {
        self.extra_paths(
            "extensions.claudePlugins",
            &self
                .loaded
                .settings
                .get::<ExtensionsSettings>()
                .claude_plugins,
        )
    }

    /// The MCP servers the Claude plugins declare under `mcpServers` in their manifests, each with
    /// the manifest it came from. Each discovery diagnostic is pushed to `warnings`, not printed.
    /// Fails when an `extensions.claudePlugins` entry cannot be resolved.
    pub fn plugin_mcp(&self, warnings: &mut Vec<String>) -> Result<Vec<PluginMcp>> {
        let (plugins, diagnostics) = plugins::discover(&self.plugin_roots()?);
        warnings.extend(diagnostics.into_iter().map(|line| format!("warning: {line}")));
        Ok(plugins
            .into_iter()
            .filter_map(|plugin| {
                let servers = plugin.mcp_servers?;
                Some(PluginMcp {
                    plugin: plugin.name,
                    source: plugin.root.join(MANIFEST_FILE),
                    servers,
                })
            })
            .collect())
    }

    /// Each warning is pushed to `warnings`, not printed.
    /// Fails when a `playbooks` entry cannot be resolved.
    pub fn playbooks_collecting(&self, warnings: &mut Vec<String>) -> Result<Vec<PlaybookFile>> {
        let extra = self.extra_paths("playbooks", &self.loaded.settings.playbooks)?;
        let selected = self.selected_profile();
        let seed = self.seed();
        // The profile's own folder first, then each parent's, nearest first: the first source wins a name.
        let mut sources: Vec<SkillSource> = selected
            .profile
            .dirs
            .iter()
            .map(|dir| SkillSource::Dir(dir.join(PLAYBOOKS_DIR)))
            .collect();
        sources.extend(extra.into_iter().map(SkillSource::Path));
        if let Some(dir) = self.project_config() {
            sources.push(SkillSource::Dir(dir.join(&self.app.playbooks_dir_name)));
        }
        sources.push(SkillSource::Dir(
            self.agent_dir.join(&self.app.playbooks_dir_name),
        ));
        if self.loaded.settings.get::<FactorySettings>().enabled {
            sources.push(SkillSource::Shipped(
                seed.join(PROFILES_DIR)
                    .join(FACTORY_DIR)
                    .join(PLAYBOOKS_DIR),
            ));
        }
        sources.push(SkillSource::Shipped(
            self.agent_dir.join(BASE_DIR).join(PLAYBOOKS_DIR),
        ));
        sources.extend(
            selected
                .profile
                .seed_playbook_dirs(seed)
                .into_iter()
                .map(SkillSource::Shipped),
        );
        let key: Vec<(u8, PathBuf)> = sources
            .iter()
            .map(|source| match source {
                SkillSource::Dir(path) => (0, path.clone()),
                SkillSource::Path(path) => (1, path.clone()),
                SkillSource::Shipped(path) => (2, path.clone()),
            })
            .collect();
        let (playbooks, load_warnings) = match self.kept.playbooks.get(&key) {
            Some(held) => held,
            None => {
                let mut watched = crate::generation::Watched::default();
                for (_, path) in &key {
                    watched.listing(path);
                }
                let (playbooks, diagnostics) = playbook::load(&sources);
                let load_warnings: Arc<[String]> = diagnostics
                    .into_iter()
                    .map(|diagnostic| {
                        format!("warning: {}: {}", diagnostic.path.display(), diagnostic.message)
                    })
                    .collect();
                let held = (Arc::<[PlaybookFile]>::from(playbooks), load_warnings);
                self.kept.playbooks.keep(key, watched, held.clone());
                held
            }
        };
        warnings.extend(load_warnings.iter().cloned());
        Ok(playbooks.to_vec())
    }

    /// The `key` entries from the settings, resolved against the directory of the layer file that
    /// set the key, so a relative entry names the same place wherever the run starts. The agent
    /// directory stands in when no layer set the key, which only happens with an empty list.
    pub(crate) fn extra_paths(&self, key: &str, entries: &[String]) -> Result<Vec<PathBuf>> {
        let source = self.loaded.source(key);
        let base = source
            .and_then(Path::parent)
            .unwrap_or(self.agent_dir.as_path());
        let file = source.unwrap_or(self.agent_dir.as_path());
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let path = resolve_to_cwd(entry, base).with_context(|| {
                format!(
                    "{key} entry \"{entry}\" in {} does not resolve",
                    file.display()
                )
            })?;
            paths.push(path);
        }
        Ok(paths)
    }

    /// The context files the prompt embeds: none when the app config turns them off.
    pub fn context_files(&self) -> Vec<context::ContextFile> {
        if self.app.no_context_files {
            Vec::new()
        } else {
            let mut diagnostics = Vec::new();
            let files = context::discover(
                &self.cwd,
                &self.agent_dir,
                &self.app.context_file_names,
                self.loaded.settings.context_import_max_depth,
                CONTEXT_IMPORT_MAX_BYTES,
                self.app.context.max_expanded_bytes,
                &mut diagnostics,
            );
            print_warnings_once(&diagnostics);
            files
        }
    }

    /// The directory handoff notes go in and are loaded from: `handoff.dir`, else the project's
    /// default session directory under the agent's sessions root. `/handoff` writes here and a new
    /// session loads from here, so both call this one function.
    pub(crate) fn handoff_dir(&self) -> Result<PathBuf> {
        let sessions_root = self.agent_dir.join(&self.app.sessions_dir_name);
        frank_session::session::handoff_note::dir(
            self.loaded.settings.get::<HandoffSettings>(),
            &self.cwd,
            &sessions_root,
        )
    }

    /// The handoff note a new session of this project loads: none when the app config turns context
    /// files off or `handoff.loadOnStart` is false, else the newest note in the handoff directory.
    pub fn handoff_note(&self) -> Option<frank_session::session::handoff_note::HandoffNote> {
        if self.app.no_context_files || !self.loaded.settings.get::<HandoffSettings>().load_on_start
        {
            return None;
        }
        // A `handoff.dir` that does not resolve holds no note to load; the `/handoff` that writes
        // there reports the same resolution error.
        frank_session::session::handoff_note::load(&self.handoff_dir().ok()?)
    }

    /// Where the loader reads seats from: the agent directory, the project's config directory
    /// (trusted or not), and the directory names the settings give.
    pub fn role_roots(&self) -> frank_loader::RoleRoots {
        let project = self.cwd.join(&self.app.project_config_dir);
        frank_loader::RoleRoots {
            agent_dir: self.agent_dir.clone(),
            project: self.trusted.then(|| project.clone()),
            untrusted_project: (!self.trusted).then_some(project),
            roles: self.loaded.settings.roles_dir.clone(),
            agents: self.app.agents_dir_name.clone(),
            // The loader's own production caller (`shipped_seats`, frank-loader/src/shipped_pack.rs) uses 4.
            max_extends_depth: MAX_EXTENDS_DEPTH,
        }
    }

    /// The context files for a role: `names` replaces the settings' name list only, so the roots
    /// `discover` walks do not change. `None` keeps the settings, and `noContextFiles` still wins.
    pub fn context_files_for(&self, names: Option<&[String]>) -> Vec<context::ContextFile> {
        if self.app.no_context_files {
            return Vec::new();
        }
        match names {
            Some(names) => {
                let mut diagnostics = Vec::new();
                let files = context::discover(
                    &self.cwd,
                    &self.agent_dir,
                    names,
                    self.loaded.settings.context_import_max_depth,
                    CONTEXT_IMPORT_MAX_BYTES,
                    self.app.context.max_expanded_bytes,
                    &mut diagnostics,
                );
                print_warnings_once(&diagnostics);
                files
            }
            None => {
                // the reference's carry-over: a child inherits the workspace, the skills, the rules and the
                // context files, but not `AGENTS.md`, which addresses the root agent. A child that
                // read it would inherit orders its assignment never gave it.
                let mut found = self.context_files();
                found.retain(|file| {
                    file.path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_none_or(|name| {
                            !self.app.context_file_names.iter().any(|own| own == name)
                        })
                });
                found
            }
        }
    }
}

/// The most `extends` links a seat's chain may hold when [`Setup::role_roots`] builds the loader
/// roots. No config key sets it.
const MAX_EXTENDS_DEPTH: usize = 4;

/// Largest `@import` the context loader reads, in bytes. No config key sets it; this is the size every
/// `discover` call in frank-loader's own context tests passes.
pub const CONTEXT_IMPORT_MAX_BYTES: u64 = 1024 * 1024;

/// Prints each collected warning, one per line, through `emit_warning`.
pub fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        emit_warning(warning);
    }
}

/// The directories the loaded playbooks sit in, each listed once in load order.
pub fn playbook_dirs(setup: &Setup) -> Vec<PathBuf> {
    let mut playbook_dirs: Vec<PathBuf> = Vec::new();
    for playbook in setup
        .playbooks_collecting(&mut Vec::new())
        .unwrap_or_default()
    {
        if let Some(dir) = playbook.path().parent()
            && !playbook_dirs.iter().any(|seen| seen == dir)
        {
            playbook_dirs.push(dir.to_owned());
        }
    }
    playbook_dirs
}

static PRINTED_ONCE: LazyLock<Mutex<std::collections::BTreeSet<String>>> =
    LazyLock::new(Mutex::default);

/// A raw stderr line while the alternate screen is up corrupts the chat, so warnings go to the
/// sink the chat installs instead.
static WARNING_SINK: RwLock<Option<UnboundedSender<String>>> = RwLock::new(None);

/// Installed by the chat that owns the screen when it starts, and removed with `None` when it
/// ends. While one is installed, `emit_warning` sends to it.
pub fn set_warning_sink(sink: Option<UnboundedSender<String>>) {
    *WARNING_SINK
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = sink;
}

/// Lines `report_once` registered; the value is whether the line has gone out.
static ONCE_LINES: LazyLock<Mutex<std::collections::BTreeMap<String, bool>>> =
    LazyLock::new(Mutex::default);

/// Marks `line` as one this process writes once: `first_report` passes it the first time only.
pub(crate) fn report_once(line: &str) {
    ONCE_LINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(line.to_owned())
        .or_default();
}

/// Whether `line` should go out. A line `report_once` registered goes out the first time only.
/// Of the rest, any line that is not a retired-seat notice goes out, and a notice the first time
/// this process sees it, with or without its `frank: warning: ` prefix.
pub(crate) fn first_report(line: &str) -> bool {
    if let Some(reported) = ONCE_LINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get_mut(line)
    {
        return !std::mem::replace(reported, true);
    }
    // Apart from `PRINTED_ONCE`, whose lock is held while `emit_warning` runs.
    static REPORTED_RETIRED: LazyLock<Mutex<std::collections::BTreeSet<String>>> =
        LazyLock::new(Mutex::default);
    frank_loader::retired_notice(line).is_none_or(|notice| {
        REPORTED_RETIRED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(notice.to_owned())
    })
}

/// Sends one warning line to the installed sink and writes it to the process log. With no sink,
/// or a sink whose receiver has gone, it prints the line to stderr. A line `first_report` refuses is
/// dropped: a repeat of a `report_once` line, or of a retired-seat notice for one folder.
pub fn emit_warning(line: &str) {
    if !first_report(line) {
        return;
    }
    let sent = WARNING_SINK
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .is_some_and(|sink| sink.send(line.to_owned()).is_ok());
    if sent {
        let _ = frank_machine::process_log::write_line(line);
    } else {
        eprintln!("{line}");
    }
}

/// `print_warnings` for a warning every settings load repeats: a line already printed by this
/// process is not printed again.
fn print_warnings_once(warnings: &[String]) {
    let mut seen = PRINTED_ONCE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for warning in warnings {
        if seen.insert(warning.clone()) {
            emit_warning(warning);
        }
    }
}

/// The agent directory's plugins root: the directory `frank plugin install` links a plugin into,
/// and the one whose child directories hold the `skills/` and `prompts/` roots the run loads.
/// A plugin child of another name contributes nothing.
pub fn plugins_dir(agent_dir: &Path) -> PathBuf {
    agent_dir.join("plugins")
}

/// The linked plugin directories under `plugins_dir`, in name order. No plugins directory is the
/// normal case and yields nothing; any other read error is one warning line in `warnings`.
fn plugin_dirs(agent_dir: &Path, warnings: &mut Vec<String>) -> Vec<PathBuf> {
    let dir = plugins_dir(agent_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            warnings.push(format!(
                "warning: cannot read plugins dir {}: {error}",
                dir.display()
            ));
            return Vec::new();
        }
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    paths
}

/// The skills the run lists: the profile's directories first, nearest first, then the `extra`
/// paths from settings, then the trusted project's `<dirName>`, then the agent directory's, then
/// the plugin and contributed directories, and last the agent directory's shipped `base/skills`.
/// An earlier source shadows a later one of the same name, so a user's copy of a shipped skill wins
/// without a warning; a clash between two other sources is reported. `extra` is already resolved.
/// `project_config` is the trusted project config directory, or `None`. Each diagnostic is pushed
/// to `warnings` as a warning line.
#[allow(clippy::too_many_arguments)]
pub fn load_skills(
    app: &AppDoc,
    agent_dir: &Path,
    seed: &Path,
    project_config: Option<&Path>,
    extra: &[PathBuf],
    profile_dirs: &[PathBuf],
    contributed: &[PathBuf],
    warnings: &mut Vec<String>,
) -> Vec<Skill> {
    if safe::active() {
        return Vec::new();
    }
    let mut sources: Vec<SkillSource> =
        profile_dirs.iter().cloned().map(SkillSource::Dir).collect();
    sources.extend(extra.iter().cloned().map(SkillSource::Path));
    if let Some(dir) = project_config {
        sources.push(SkillSource::Dir(dir.join(&app.skills.dir_name)));
    }
    sources.push(SkillSource::Dir(agent_dir.join(&app.skills.dir_name)));
    sources.extend(
        plugin_dirs(agent_dir, warnings)
            .into_iter()
            .map(|path| SkillSource::Dir(path.join(&app.skills.dir_name))),
    );
    sources.extend(contributed.iter().cloned().map(SkillSource::Dir));
    sources.push(SkillSource::Shipped(
        agent_dir.join(BASE_DIR).join(SKILLS_DIR),
    ));
    sources.push(SkillSource::Shipped(
        seed.join(PROFILES_DIR).join(BASE_DIR).join(SKILLS_DIR),
    ));
    let limits = SkillLimits {
        name_max: app.skills.max_name_length,
        description_max: app.skills.max_description_length,
        file_bytes: app.skills.max_file_bytes,
    };
    let (loaded, diagnostics) = skills::load(&sources, &limits);
    for diagnostic in diagnostics {
        warnings.push(format!(
            "warning: {}: {}",
            diagnostic.path.display(),
            diagnostic.message
        ));
    }
    loaded
}

/// The prompt templates the run expands: the `extra` paths from settings first, then the trusted
/// project's `<dirName>`, then the agent directory's, so an earlier source shadows a later one of
/// the same name. `extra` is already resolved. `commands` is the resolved commands directory, or
/// `None`; its files load last, recursively, so a prompt template shadows a command of the same
/// name. `project_config` is the trusted project config directory, or `None`. Each diagnostic is
/// pushed to `warnings` as a warning line.
pub fn load_templates(
    app: &AppDoc,
    agent_dir: &Path,
    project_config: Option<&Path>,
    extra: &[PathBuf],
    commands: Option<&Path>,
    contributed: &[PathBuf],
    warnings: &mut Vec<String>,
) -> Vec<PromptTemplate> {
    if safe::active() {
        return Vec::new();
    }
    let mut sources: Vec<SkillSource> = extra.iter().cloned().map(SkillSource::Path).collect();
    if let Some(dir) = project_config {
        sources.push(SkillSource::Dir(dir.join(&app.prompt_templates.dir_name)));
    }
    sources.push(SkillSource::Dir(
        agent_dir.join(&app.prompt_templates.dir_name),
    ));
    sources.extend(
        plugin_dirs(agent_dir, warnings)
            .into_iter()
            .map(|path| SkillSource::Dir(path.join(&app.prompt_templates.dir_name))),
    );
    sources.extend(contributed.iter().cloned().map(SkillSource::Dir));
    let (loaded, diagnostics) = templates::load(
        &sources,
        commands,
        app.prompt_templates.description_max_chars,
    );
    for diagnostic in diagnostics {
        warnings.push(format!(
            "warning: {}: {}",
            diagnostic.path.display(),
            diagnostic.message
        ));
    }
    loaded
}

/// The directory the TypeScript host reads extensions from under the agent directory and under the
/// project config directory (through the default `extensions.tsRoots`).
pub const EXTENSIONS_DIR: &str = "extensions";

/// The directories the TypeScript host may read: the agent directory's `extensions`, then each
/// `extensions.tsRoots` entry, absolute or relative to `cwd` when `trusted`. Not filtered to existing
/// directories, so the input stamp sees one that is created later.
pub fn ts_root_candidates(
    ext: &ExtensionsSettings,
    agent_dir: &Path,
    cwd: &Path,
    trusted: bool,
) -> Vec<PathBuf> {
    let mut roots = vec![agent_dir.join(EXTENSIONS_DIR)];
    for entry in &ext.ts_roots {
        let path = Path::new(entry);
        if path.is_absolute() {
            roots.push(path.to_path_buf());
        } else if trusted {
            roots.push(cwd.join(path));
        }
    }
    roots
}

/// One input a loader reads: a file, or a directory searched to `depth` levels below it (`Tree(dir, 0)`
/// is the directory and its direct entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoaderInput {
    File(PathBuf),
    Tree(PathBuf, u8),
}

/// Every file and directory the loaders read for this setup, each with the depth its loader reads
/// below it. The loaders and this list join the same names (`AppDoc` dir names, `RULES_DIR`,
/// `prompt::TEMPLATES_DIR`, the prompt file names), and `input_stamp` folds exactly this list, so a
/// root a loader reads is a root the stamp sees. The agent directory and the project config directory
/// are listed by name, never walked whole: a state directory (sessions, lanes, daemon, data) is not an
/// input. The settings-named roots (extra playbook, prompt, skill and command paths, Claude plugins,
/// TypeScript roots) come from the settings.
pub fn loader_inputs(setup: &Setup) -> Vec<LoaderInput> {
    use LoaderInput::{File, Tree};
    let agent = setup.agent_dir.as_path();
    let project = setup.cwd.join(&setup.app.project_config_dir);
    let app = &setup.app;
    let settings = &setup.loaded.settings;
    let mut inputs = Vec::new();

    // Each settings layer, the toml file then its yaml fallbacks.
    for layer in [setup.global_file.clone(), project.join(frank_settings::FILE)] {
        inputs.push(File(layer.with_extension("yaml")));
        inputs.push(File(layer.with_extension("yml")));
        inputs.push(File(layer));
    }
    inputs.push(File(agent.join(STORE_FILE)));
    inputs.push(File(agent.join(USER_MODELS_FILE)));
    inputs.push(File(agent.join(RELAY_ROWS_FILE)));
    inputs.extend(frank_archive::accounts::file_path(agent).map(File));

    // Seats: the agent directory, then the project's directory whether or not it is trusted.
    let roots = setup.role_roots();
    for base in std::iter::once(&roots.agent_dir)
        .chain(roots.project.iter())
        .chain(roots.untrusted_project.iter())
    {
        inputs.push(Tree(base.join(&roots.roles), 3));
        inputs.push(Tree(base.join(&roots.agents), 3));
    }

    // What both config directories hold for the loaders. A skill folder is searched without a limit by
    // its loader; the stamp folds three levels of it.
    for base in [agent, project.as_path()] {
        inputs.push(Tree(base.join(&app.skills.dir_name), 3));
        inputs.push(Tree(base.join(&app.prompt_templates.dir_name), 0));
        inputs.push(Tree(base.join(&app.playbooks_dir_name), 0));
        inputs.push(Tree(base.join(frank_loader::rules::RULES_DIR), 0));
        inputs.push(File(base.join(frank_loader::rules::RULES_FILE)));
        inputs.push(Tree(base.join(crate::prompt::TEMPLATES_DIR), 0));
        for name in [
            crate::prompt::SYSTEM_FILE,
            crate::prompt::APPEND_FILE,
            crate::prompt::SYSTEM_TEMPLATE_FILE,
            crate::prompt::SUBAGENT_TEMPLATE_FILE,
        ] {
            inputs.push(File(base.join(name)));
        }
        inputs.push(File(base.join(&app.mcp.config_file)));
    }

    // The agent directory alone: its profiles, base folder, plugins, themes, hooks, context files.
    inputs.push(Tree(agent.join(PROFILES_DIR), 4));
    inputs.push(Tree(agent.join(BASE_DIR), 3));
    inputs.push(Tree(plugins_dir(agent), 3));
    inputs.push(Tree(chat_theme::theme_dir(agent), 0));
    inputs.push(Tree(agent.join(HOOKS_DIR), 1));
    inputs.push(File(agent.join(DISABLED_FILE)));
    inputs.extend(
        app.context_file_names
            .iter()
            .map(|name| File(agent.join(name))),
    );

    // The safety gate's deny file, read from the working directory on every agent build.
    inputs.push(File(
        setup.cwd.join(
            &settings
                .get::<frank_settings::safety::SafetySettings>()
                .deny_file,
        ),
    ));

    // The TypeScript roots are folded whether or not the project is trusted: trust is itself an
    // input (`trust.json`), and an untrusted root that exists costs one stat. The host follows a
    // package's `pi.extensions` paths to any depth; the stamp folds two levels, which reaches
    // `<root>/<pkg>/src/<file>`.
    for root in ts_root_candidates(
        settings.get::<ExtensionsSettings>(),
        agent,
        &setup.cwd,
        true,
    ) {
        inputs.push(Tree(root, 2));
    }

    // The settings-named roots, each at the depth its loader reads: flat playbook and prompt paths,
    // recursive skill, command and plugin paths.
    let commands = std::slice::from_ref(&settings.get::<TemplatesSettings>().commands_dir);
    for dir in setup
        .extra_paths("playbooks", &settings.playbooks)
        .unwrap_or_default()
    {
        inputs.push(Tree(dir, 0));
    }
    for dir in setup
        .extra_paths("prompts", &settings.prompts)
        .unwrap_or_default()
    {
        inputs.push(Tree(dir, 0));
    }
    for dir in setup
        .extra_paths("skills", &settings.skills)
        .unwrap_or_default()
    {
        inputs.push(Tree(dir, 3));
    }
    for dir in setup
        .extra_paths("templates.commandsDir", commands)
        .unwrap_or_default()
    {
        inputs.push(Tree(dir, 3));
    }
    for dir in setup.plugin_roots().unwrap_or_default() {
        inputs.push(Tree(dir, 3));
    }
    inputs
}

/// The directories a chat's sessions live in: `dir` is the one the chat works in, and `root` is
/// the directory whose project directories the picker's all-projects scope reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDirs {
    pub dir: PathBuf,
    pub root: PathBuf,
}

/// The session directory: `flag`, else the env override (set but empty is an error naming
/// `env_name`), else the settings' `sessionDir` (empty counts unset), else the default directory
/// for `cwd` under `sessions_root`. Explicit values resolve against `cwd` and are their own root;
/// the default's root is `sessions_root`. A set but empty env override is an error naming
/// `env_name`, refused before the flag, the settings and `--no-session` are considered.
pub fn session_dir(
    flag: Option<&Path>,
    env_name: &str,
    env_value: Option<&str>,
    settings_dir: Option<&str>,
    cwd: &Path,
    sessions_root: &Path,
) -> Result<SessionDirs> {
    let env_value = frank_config::app::env_path_override(env_name, env_value)?;
    let flag_text = flag
        .map(|dir| {
            dir.to_str()
                .with_context(|| format!("session directory {} is not UTF-8", dir.display()))
        })
        .transpose()?;
    let explicit = flag_text
        .or(env_value)
        .or(settings_dir.filter(|value| !value.is_empty()));
    match explicit {
        Some(text) => {
            let dir = resolve_to_cwd(text, cwd)?;
            Ok(SessionDirs {
                root: dir.clone(),
                dir,
            })
        }
        None => {
            let cwd_text = cwd
                .to_str()
                .with_context(|| format!("working directory {} is not UTF-8", cwd.display()))?;
            Ok(SessionDirs {
                dir: default_session_dir(cwd_text, sessions_root),
                root: sessions_root.to_path_buf(),
            })
        }
    }
}

/// Whether a `--session` or `--fork` value names a file rather than an id: it has a separator or a
/// `.jsonl` suffix.
pub fn names_session_file(target: &str) -> bool {
    target.contains(['/', '\\']) || target.ends_with(".jsonl")
}

/// The folders an id lookup in `dir` reads, for a chat that works in `cwd`. When `dir` is the default
/// folder `default_session_dir` names for `cwd` under its sessions root, the folders of the old paths
/// that are symlinks to `cwd` are read too (`linked_session_dirs`). An explicit `--session-dir` is read
/// alone.
pub(crate) fn id_lookup_dirs(dir: &Path, cwd: &Path) -> Vec<PathBuf> {
    let Some(root) = dir.parent() else {
        return vec![dir.to_path_buf()];
    };
    let is_default = cwd
        .to_str()
        .is_some_and(|text| default_session_dir(text, root).as_path() == dir);
    if is_default {
        frank_session::session::store::linked_session_dirs(root, dir)
    } else {
        vec![dir.to_path_buf()]
    }
}

/// The path a `--session`, `--fork` or `switch_session` target names. A file is resolved against
/// `cwd`. Otherwise the target is an id: the first of `dirs` holding that exact id wins, else it is
/// a prefix that must match exactly one distinct id across all `dirs`. An ambiguous prefix is an
/// error that lists the matching ids.
pub(crate) fn session_path(target: &str, dirs: &[&Path], cwd: &Path) -> Result<PathBuf> {
    if names_session_file(target) {
        return resolve_to_cwd(target, cwd);
    }
    let mut prefixed: Vec<(String, PathBuf)> = Vec::new();
    for dir in dirs {
        for (path, header) in SessionManager::headers(dir) {
            if header.id == target {
                return Ok(path);
            }
            if !target.is_empty()
                && header.id.starts_with(target)
                && !prefixed.iter().any(|(id, _)| *id == header.id)
            {
                prefixed.push((header.id, path));
            }
        }
    }
    // No local transcript matches: a moved one is found by the same rules, and its open says where it is.
    if prefixed.is_empty() {
        for dir in dirs {
            for (id, path) in frank_session::session::transcript_offload::moved_matching(dir, target) {
                if id == target {
                    return Ok(path);
                }
                if !prefixed.iter().any(|(held, _)| *held == id) {
                    prefixed.push((id, path));
                }
            }
        }
    }
    if prefixed.len() > 1 {
        let ids: Vec<&str> = prefixed.iter().map(|(id, _)| id.as_str()).collect();
        anyhow::bail!(
            "session id prefix {target} is ambiguous: it matches {}",
            ids.join(", ")
        );
    }
    prefixed.pop().map(|(_, path)| path).with_context(|| {
        let searched: Vec<String> = dirs.iter().map(|dir| dir.display().to_string()).collect();
        format!("no session with id {target} in {}", searched.join(", "))
    })
}

/// The tool list from `defaultTools`. A name that is not a built-in tool is left out and reported
/// once on stderr, so a settings file that names a retired tool still runs. Matches pi's
/// `settingsManager.getDefaultTools() ?? DEFAULT_TOOL_NAMES` (sdk.ts:282) with the
/// repository's own ten-tool default (pi's DEFAULT_TOOL_NAMES is read/bash/edit/write).
pub fn resolve_tool_names(names: &[String]) -> Result<Vec<ToolName>> {
    Ok(names
        .iter()
        .filter_map(|name| {
            let tool = crate::tool_table::lookup(name);
            if tool.is_none() {
                let line = format!("unknown tool in defaultTools: {name}");
                report_once(&line);
                emit_warning(&line);
            }
            tool
        })
        .collect())
}

/// The override file `name`: the project's copy when `project_dir` is given and has one, else the
/// agent directory's copy. `None` when neither exists.
pub fn override_file(
    name: &str,
    project_dir: Option<&Path>,
    agent_dir: &Path,
) -> Result<Option<String>> {
    let Some(path) = override_file_path(name, project_dir, agent_dir) else {
        return Ok(None);
    };
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(Some(
        text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned(),
    ))
}

/// The path `override_file` reads for `name`: the project's copy when `project_dir` is given and
/// has one, else the agent directory's copy, else `None`. The safe floor reads neither.
pub fn override_file_path(
    name: &str,
    project_dir: Option<&Path>,
    agent_dir: &Path,
) -> Option<PathBuf> {
    if safe::active() {
        return None;
    }
    project_dir
        .map(|dir| dir.join(name))
        .filter(|path| path.exists())
        .or_else(|| Some(agent_dir.join(name)).filter(|path| path.exists()))
}

/// The setup a rebuild starts from: one read here, or the one the caller already holds.
pub(super) enum LoadedSetup {
    Fresh(Box<Setup>),
    Kept(Arc<Setup>),
}

pub(super) fn load_setup(cwd: Option<&Path>, trust_override: Option<bool>) -> Result<Setup> {
    match cwd {
        Some(cwd) => Setup::load_in(cwd.to_path_buf(), trust_override),
        None => Setup::load(trust_override),
    }
}

/// Whether the profile a session records is the one the loaded setup already runs under, so the
/// generation can be kept. A session that records no profile takes the loaded one, which is the
/// same load. A session that records its profile as chosen keeps the generation only when that
/// generation holds the pin: an unpinned generation reloads, and the resume pins the profile as a
/// startup resume does.
pub(super) fn profile_is_current(setup: &Setup, session: &SessionManager) -> Result<bool> {
    if !profile_resume::applies() {
        return Ok(true);
    }
    let Some(held) = session.profile_record()? else {
        return Ok(true);
    };
    let selected = setup.selected_profile();
    Ok(held.name == selected.name
        && held.fingerprint == selected.fingerprint()
        && (!held.chosen || setup.profile_override.is_some()))
}

/// Refuses a `--session-id` open of `id` when a daemon session of that id is held outside the
/// open's project and session directory. The daemon keeps one session per id, so a second one
/// would replace the held entry and share its descriptor and job journal. `held_file` is the
/// held session's file; a session with no file is held to its project alone.
pub fn refuse_held_session_id(
    id: &str,
    held_cwd: &Path,
    held_file: Option<&Path>,
    cwd: &Path,
    dir: &Path,
) -> Result<()> {
    let in_scope = held_cwd == cwd && held_file.is_none_or(|file| file.parent() == Some(dir));
    ensure!(
        in_scope,
        "session id {id} is held by a session in {}; pick another id",
        held_cwd.display()
    );
    Ok(())
}

/// The fields of a daemon descriptor a `--session-id` open checks.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeldDescriptor {
    cwd: PathBuf,
    session_file: Option<PathBuf>,
}

/// Refuses a `--session-id` open that the daemon's descriptor for `id` holds out of scope. The
/// daemon writes `<daemon.dir>/sessions/<id>.json` for each session it holds, running or not, so a
/// run that builds its own session checks the same file. A descriptor that does not parse is no
/// held session, as the daemon skips it.
pub fn refuse_descriptor_held_id(setup: &Setup, id: &str, cwd: &Path, dir: &Path) -> Result<()> {
    assert_valid_session_id(id)?;
    let daemon = setup.loaded.settings.get::<DaemonSettings>();
    let daemon_dir =
        frank_fs::path_utils::resolve_under(&setup.agent_dir, &daemon.dir, "daemon", "daemon.dir")
            .unwrap_or_else(|_| setup.agent_dir.join("daemon"));
    let Ok(text) = fs::read_to_string(daemon_dir.join("sessions").join(format!("{id}.json")))
    else {
        return Ok(());
    };
    let Ok(held) = serde_json::from_str::<HeldDescriptor>(&text) else {
        return Ok(());
    };
    refuse_held_session_id(id, &held.cwd, held.session_file.as_deref(), cwd, dir)
}

/// The session `flags` name, opened in `dir`. `session` and `fork` name a session by path or id.
/// `fork` copies that session into a new file in `dir` and opens the copy. `session_id` opens the
/// session in `dir` whose header id is exactly that id, or creates one with that id. With none of
/// `session`, `fork`, `session_id` nor `continue_session`, a new session is created in `dir`.
/// `no_session` keeps the run in memory. A `name` is appended as a `session_info` entry once the
/// session is open.
///
/// The open reads and parses the whole transcript, so it runs on a blocking thread, off the daemon's loop.
pub(super) async fn open_session(
    flags: &SessionFlags<'_>,
    install: bool,
    dir: &Path,
    cwd: &Path,
    title_max_chars: usize,
) -> Result<(SessionManager, Option<ForkCopyGuard>)> {
    let SessionFlags { no_session, continue_session, lease_session, .. } = *flags;
    let print = flags.overrides.print;
    let session = flags.session.map(str::to_owned);
    let fork = flags.fork.map(str::to_owned);
    let session_id = flags.session_id.map(str::to_owned);
    let claimed = flags.claimed.map(|(path, id)| (path.to_owned(), id.to_owned()));
    let name = flags.name.map(str::to_owned);
    let dir = dir.to_path_buf();
    let cwd = cwd.to_path_buf();
    // No process-wide writer wait here: opens that read no transcript never wait, and an open that
    // reads one calls `flush_path` in `load_inner` / `fork_from_keep_lane` only when that path has
    // queued writes, off the serve loop on this blocking thread.
    tokio::task::spawn_blocking(move || {
        let overrides = RunOverrides { print, ..Default::default() };
        let flags = SessionFlags {
            no_session,
            continue_session,
            session: session.as_deref(),
            fork: fork.as_deref(),
            session_id: session_id.as_deref(),
            claimed: claimed.as_ref().map(|(path, id)| (path.as_str(), id.as_str())),
            lease_session,
            name: name.as_deref(),
            session_dir: None,
            overrides: &overrides,
        };
        open_session_blocking(&flags, install, &dir, &cwd, title_max_chars)
    })
    .await
    .context("the session open thread failed")?
}

fn open_session_blocking(
    flags: &SessionFlags<'_>,
    install: bool,
    dir: &Path,
    cwd: &Path,
    title_max_chars: usize,
) -> Result<(SessionManager, Option<ForkCopyGuard>)> {
    // Declared before the session so it drops after it.
    let mut fork_copy = None;
    let mut session = if flags.no_session {
        SessionManager::in_memory()
    } else if let Some((path, id)) = flags.claimed {
        // The file opens at its path and, while still unwritten, keeps this id instead of a minted one.
        assert_valid_session_id(id)?;
        if flags.lease_session {
            SessionManager::open_claimed_leased(Path::new(path), id)?
        } else {
            SessionManager::open_claimed(Path::new(path), id)?
        }
    } else if let Some(target) = flags.session {
        let folders = id_lookup_dirs(dir, cwd);
        let folders: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();
        let path = session_path(target, &folders, cwd)?;
        // Decided before the open: a print run marks only a transcript this open creates. A file that
        // already exists, in either form, keeps its header as it was.
        let fresh = flags.overrides.print && frank_session::session::store_caps::resolve_transcript(&path).is_none();
        let mut session = if flags.lease_session { SessionManager::open_leased(&path)? } else { SessionManager::open(&path)? };
        if fresh {
            session.set_origin(frank_session::session::entries::SessionOrigin::Print);
        }
        session
    } else if let Some(target) = flags.fork {
        // A fork's header is written at once, so an origin stamp here would not reach disk; /resume excludes forks by kind.
        let folders = id_lookup_dirs(dir, cwd);
        let folders: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();
        let (forked, copy) = fork_session(&session_path(target, &folders, cwd)?, dir)?;
        fork_copy = Some(copy);
        forked
    } else if let Some(id) = flags.session_id {
        assert_valid_session_id(id)?;
        let folders = id_lookup_dirs(dir, cwd);
        match folders
            .iter()
            .flat_map(|folder| SessionManager::headers(folder))
            .find(|(_, header)| header.id == id)
        {
            Some((path, _)) if flags.lease_session => SessionManager::open_leased(&path)?,
            Some((path, _)) => SessionManager::open(&path)?,
            None => {
                // A moved session keeps its id, so a second one is not started under it.
                let moved: Vec<(String, PathBuf)> = folders
                    .iter()
                    .flat_map(|folder| frank_session::session::transcript_offload::moved_matching(folder, id))
                    .collect();
                if let Some((_, path)) = moved.iter().find(|(held, _)| held == id) {
                    frank_session::session::transcript_offload::refuse_moved(path)?;
                }
                let mut session = SessionManager::create_with_id(dir, id);
                if flags.overrides.print {
                    session.set_origin(frank_session::session::entries::SessionOrigin::Print);
                }
                if flags.lease_session {
                    session.take_lifetime_lease()?;
                }
                session
            }
        }
    } else if flags.continue_session {
        // `continue_recent` starts a new session when the directory holds no root session.
        let fresh = SessionManager::continue_target(dir).is_none();
        let mut session = if flags.lease_session {
            SessionManager::continue_recent_leased(dir)?
        } else {
            SessionManager::continue_recent(dir)?
        };
        if fresh && flags.overrides.print {
            session.set_origin(frank_session::session::entries::SessionOrigin::Print);
        }
        session
    } else {
        let mut session = SessionManager::create(dir);
        // Every print-mode run that creates a session marks it, so `/resume` leaves it out;
        // resuming or continuing an existing session leaves its header as it was.
        if flags.overrides.print {
            session.set_origin(frank_session::session::entries::SessionOrigin::Print);
        }
        if flags.lease_session {
            session.take_lifetime_lease()?;
        }
        session
    };
    // Before the first row the open or the build writes.
    if install {
        session.install();
    }
    if let Some(name) = flags.name {
        // The command line cuts and flattens a `--name` exactly as `/title` does, so both write
        // the same one-line title under the same `session.titleMaxChars` cap.
        let title = sanitize_session_title(name, title_max_chars)
            .map_err(|reason| anyhow::anyhow!(reason))?;
        session.append_session_info(&title)?;
    }
    Ok((session, fork_copy))
}

/// Copies `source` into `dir` for a `--fork`, with the source's todo list. The guard owns the copy
/// from here: it removes it unless the start that asked for it keeps it. A root chat's fork is never
/// a lane session, even from a lane-headed source.
fn fork_session(source: &Path, dir: &Path) -> Result<(SessionManager, ForkCopyGuard)> {
    let forked = SessionManager::fork_from_keep_lane(source, dir, false)?;
    let path = forked.path().context("the fork has no session file")?;
    let guard = ForkCopyGuard::new(path.to_path_buf());
    carry_fork_todo(&forked, source)?;
    Ok((forked, guard))
}

/// Gives `forked`, the session a `--fork` of `source` just wrote, the source's todo list.
fn carry_fork_todo(forked: &SessionManager, source: &Path) -> Result<()> {
    // A compressed source keeps its sidecar beside the plain name.
    let parent = frank_session::session::store_caps::plain_path(source);
    if let Some(warning) = carry_todo(forked, Some(&parent), forked.path())? {
        emit_warning(&warning);
    }
    Ok(())
}

/// The copy a `--fork` the daemon opens starts from: its header id, the session directory it was
/// written in, and the owner of its files.
#[derive(Debug)]
pub struct ForkCopy {
    pub id: String,
    pub dir: PathBuf,
    pub copy: ForkCopyGuard,
}

/// `fork` copied into a new file in the session directory the inputs name, as `open_session` copies it
/// for a run that builds its own session. The chat opens that copy by id in that directory, so the
/// daemon never re-resolves its path, and a reconnect re-opens it and copies nothing again. The inputs
/// are owned so the copy can run on a blocking thread.
pub fn fork_for_daemon(
    flag_dir: Option<PathBuf>,
    env_name: String,
    settings_dir: Option<String>,
    cwd: PathBuf,
    sessions_root: PathBuf,
    fork: String,
) -> Result<ForkCopy> {
    let dirs = session_dir(
        flag_dir.as_deref(),
        &env_name,
        env::var(&env_name).ok().as_deref(),
        settings_dir.as_deref(),
        &cwd,
        &sessions_root,
    )?;
    let folders = id_lookup_dirs(&dirs.dir, &cwd);
    let folders: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();
    let source = session_path(&fork, &folders, &cwd)?;
    let (forked, copy) = fork_session(&source, &dirs.dir)?;
    Ok(ForkCopy {
        id: forked.header().id.clone(),
        dir: dirs.dir,
        copy,
    })
}

