//! Settings: built-in defaults from `assets/config/settings-defaults.toml`, then a global file,
//! then a project file. Project values load only when the caller has trusted the project. Each
//! layer is a TOML file, or a YAML file named with a `.yaml`/`.yml` extension, with pi's key names;
//! a save writes back only the keys the caller set, into the file they came from.
//!
//! A layer's string values resolve before they merge: a leading `!command` runs once, in the
//! global layer only, and `$VAR`/`${VAR}` expand for the names on [`ENV_ALLOWLIST`]. `$$` and
//! `\!` stay literal, so a value can carry a dollar sign or a leading bang without running.
//! [`SettingsOverlay`] is the `--config` run's sparse layer: the `[bash]`, `[chat]` and `[panel]`
//! tables, read as a settings layer and merged on top of the resolved settings.

pub(crate) use std::collections::BTreeMap;
pub(crate) use std::fs;
pub(crate) use std::io;
pub(crate) use std::path::{Path, PathBuf};
pub(crate) use std::process::{Command, Stdio};
pub(crate) use std::time::{Duration, Instant};

pub(crate) use anyhow::{Context, Result, bail, ensure};
pub(crate) use frank_ai::cache::CacheRetention;
pub(crate) use frank_ai::retry::RetryPolicy;
pub(crate) use frank_types::{QueueMode, ThinkingLevel};
pub(crate) use globset::GlobBuilder;
pub(crate) use serde::Deserialize;

pub use self::overrides::{
    config_override, profile_override, set_config_override, set_profile_override,
    set_theme_override, set_tui_mode_override, theme_override,
};
pub(crate) use frank_config::app::AppDoc;
pub use frank_config::app::{APP_TOML, CompactionLimits, ShareConfig};
pub use toml;
pub use frank_config::meta::{Apply, SettingTy};
use frank_config::meta::{Category, Scope, SettingMeta};
pub use frank_fs::durable_write::DirFlush;
use frank_loader::profile::SettingsPatch;
pub(crate) use frank_theme::chat_theme::AUTO_THEME;
use frank_theme::chat_theme;
use std::any::{Any, TypeId};
use std::sync::{Arc, LazyLock};
use env_expand::expand;
pub(crate) use value_text::json_map;
pub use chat_design::ChatDesign;
pub use value_text::value_edit;
use value_text::{queue_mode_name, retention_name, skill_invocation_name, text_or_unset, trust_name};
use unknown_keys::{drop_unknown_keys, unknown_keys};
use moved_keys::check_moved_keys;
use layer_read::{Reading, UNRESOLVED_COMMAND, parse_layer, read_layer};
pub use layer_read::{validate_global_only, validate_version_fatal};

pub mod acp;
pub mod actions;
pub mod addr;
pub mod assets;
pub mod balance;
pub mod bash;
pub mod bash_limits;
pub mod bench;
pub mod browser;
pub mod build;
pub mod curation;
pub mod decision;
pub mod eval;
mod by_name;
mod env_expand;
mod logged_value;
mod unknown_keys;
mod moved_keys;
mod layer_read;
pub mod capacity;
pub mod chan;
pub mod chat;
mod chat_design;
mod chat_zone;
pub mod computer;
pub mod devices;
pub mod experiments;
pub mod factory;
pub mod fx;
pub mod fx_startup;
pub mod gate;
pub mod handoff;
pub mod inbox;
pub mod init;
pub mod lanes;
mod lanes_check;
mod lanes_value;
pub mod lane_mail;
pub mod playbook_roles;
pub mod priority;
pub mod land;
pub mod ledger;
pub mod loop_settings;
pub mod lsp;
pub mod orchestrate;
pub mod magic;
pub mod manager;
pub mod media;
pub mod msg;
pub mod panel;
mod panel_scope;
mod overrides;
mod value_text;
pub mod paths;
pub mod pretty;
pub mod prewalk;
pub mod prompt;
pub mod remote;
pub mod repos;
pub mod review;
pub mod isolation;
pub mod memory;
pub mod metrics;
pub mod sessions;
pub mod proxy;
pub mod relay;
pub mod research;
pub mod safe;
pub mod safety;
pub mod sandbox;
pub mod secrets;
pub mod session;
pub mod session_picker;
pub mod silent;
pub mod templates;
pub mod todo;
pub mod tools;
pub mod tui;
pub mod web;
pub mod ast;
pub mod backup;
pub mod context_promotion;
pub mod daemon;
pub mod goal;
pub mod hooks;
pub mod kb;
pub mod plan;
pub mod program;
pub mod replay;
pub mod rpc;
pub mod spend;
pub mod update;
pub mod judge;
pub mod mcp;
pub mod model_sets;
pub mod providers;
pub mod tool_tuning;
pub mod task; pub mod task_reviewers; pub mod task_serial;
pub mod changes;
mod writeback;
pub mod config_api;
pub mod why;
pub mod settings_d;
pub mod session_search;
pub mod tripwire;
pub mod feature_trial;

/// The settings file name in the agent directory and in the project config directory.
pub const FILE: &str = "settings.toml";

const DEFAULTS_TOML: &str = include_str!("../../../assets/config/settings-defaults.toml");

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub groups: Groups,
    pub advisor: AdvisorSettings,
    pub actions: actions::ActionsSettings,
    pub chain: Option<String>,
    pub auth_dir: Option<String>,
    pub default_model: Option<String>,
    pub default_provider: Option<String>,
    pub default_project_trust: DefaultProjectTrust,
    /// Skip startup network operations: MCP servers do not connect. `--offline` wins.
    pub offline: bool,
    pub default_thinking_level: ThinkingLevel,
    /// The named chat theme whose look applies: a built-in from `assets/themes/`, or a file in the
    /// agent directory's `themes/`.
    pub theme: String,
    /// The profile folder a launch starts from: `profiles/<name>/` under the agent directory.
    /// `/profile` switches a running session without writing it; `--save` writes this key.
    pub active_profile: String,
    /// The profile a text print run (`-p`, a bare message) takes when neither `--profile` nor `FRANK_PROFILE` names one. Empty keeps `activeProfile`.
    pub print_profile: String,
    /// The directory name a role folder tree lives under, in the agent directory and in a
    /// project's config directory.
    pub roles_dir: String,
    pub enabled_models: Vec<String>,
    /// Provider ids switched off with `frank provider off <id>`. A row or chain step on one of
    /// these providers is never routed to.
    pub disabled_providers: Vec<String>,
    /// Provider ids switched on with `frank provider on <id>`. A shipped provider is on only when it
    /// is listed here and not in `disabled_providers`; every other shipped provider is off.
    /// A shipped provider stays on, while no settings layer or profile sets this key, when an
    /// account row names it, its catalog credential env var is set and non-empty or its own-login
    /// model row's credentialCommand resolves to a usable credential.
    pub enabled_providers: Vec<String>,
    /// Agent types switched on by name, `*` for all. A seat whose `offer` is `on-request` or `factory` is off until it is listed here; `Always` seats are on without it.
    pub enabled_agents: Vec<String>,
    /// Per-model thinking levels, key `provider/id` (or a bare catalog id), value a `ThinkingLevel` name; the chat's model picker writes it and a later pick of that model restores it.
    pub thinking_levels: BTreeMap<String, String>,
    /// The startup thinking level per seat role; the thinking picker's save-as-default writes it, the chat startup and child spawns read it, `frank role show` reports it.
    pub thinking_levels_by_role: BTreeMap<String, String>,
    pub model_roles: BTreeMap<String, String>,
    /// Named model sets `frank role use` applies: set name -> (role -> catalog id or `provider/id`).
    /// Checked at load by the model set check.
    pub model_sets: BTreeMap<String, BTreeMap<String, String>>,
    pub session_dir: Option<String>,
    pub shell_path: Option<String>,
    /// Named flag lists `--alias <name>` expands, from the `[aliases]` table. A value is the flag
    /// text split on spaces, so `quick = ["--model", "gpt-5", "--thinking=high"]` is three args.
    pub aliases: BTreeMap<String, Vec<String>>,
    /// The `[priority.<level>]` tables: how a brief's `priority:` level sets width, build, land and launch.
    pub priority: BTreeMap<String, priority::PriorityLevel>,
    /// The `[experiments.<name>]` tables: which seats' lanes are split across named arms.
    pub experiments: BTreeMap<String, experiments::Experiment>,
    pub default_tools: Vec<String>,
    pub default_extension_tools: Vec<String>,
    pub default_extension_hooks: bool,
    pub default_extension_host_tools: bool,
    pub skills: Vec<String>,
    pub skill_description_chars: usize,
    /// What a `/skill:name` line sends in its place: a reference the model reads, or the body.
    pub skill_invocation: SkillInvocationSetting,
    pub prompts: Vec<String>,
    pub playbooks: Vec<String>,
    pub prompt_docs: Vec<String>,
    pub context_max_bytes: usize,
    pub context_import_max_depth: usize,
    pub tool_result_context_permille: u64,
    pub steering_mode: QueueModeSetting,
    pub follow_up_mode: QueueModeSetting,
    /// The `cacheRetention` setting, or `None` when the model row decides: its own
    /// `cacheRetention`, then the credential's default.
    pub cache_retention: Option<CacheRetention>,
    pub cache_message_window: usize,
    /// Ask a model that writes progress updates for them in place of reasoning summaries, so stream
    /// rules see the note it writes before a tool call (setting `thinkingProgressUpdates`).
    pub thinking_progress_updates: bool,
    pub http_idle_timeout_ms: u64,
    /// Milliseconds a provider request may take to show its first token before it is aborted and
    /// the route falls to the next chain step (setting `firstTokenTimeoutMs`). `0` disables it.
    pub first_token_timeout_ms: u64,
    /// Idle budgets after the last real stream event during which a ping still restarts the idle
    /// window (setting `httpIdlePingMaxMultiplier`).
    pub http_idle_ping_max_multiplier: u32,
    pub http_stream_event_max_bytes: usize,
    /// Swap the chat to a rewritten installed `frank` when it is idle, as `/restart` does. Gates the
    /// chat watcher only; the daemon's own-binary reload ignores it.
    pub reload_binary: bool,
    /// Seconds between checks of the installed `frank` file. Paces the chat watcher while
    /// `reload_binary` is on, and always paces the daemon's own-binary reload.
    pub reload_binary_poll_seconds: u64,
    /// Milliseconds a `!command` settings value may run before it resolves to the empty string.
    pub shell_command_timeout_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct AdvisorSettings {
    pub enabled: bool,
}

/// The `reloadBinary` keys. `enabled` gates the chat watcher only; the daemon reads `poll` alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reload {
    pub enabled: bool,
    /// How often the installed binary is checked, for the chat watcher and the daemon's always-on
    /// reload. A key below one second runs at one second, so `0` cannot turn the watch into a busy loop.
    pub poll: Duration,
}

impl Settings {
    pub fn reload(&self) -> Reload {
        Reload {
            enabled: self.reload_binary,
            poll: Duration::from_secs(self.reload_binary_poll_seconds.max(1)),
        }
    }

    /// The group `G`, parsed when the store loaded. A group's table is read here rather than
    /// through a field on this struct, so no reader names the store's shape.
    pub fn get<G: Group<Doc = Settings>>(&self) -> &G {
        self.groups.get::<G>()
    }

    /// `get`, for an edit.
    pub fn get_mut<G: Group<Doc = Settings>>(&mut self) -> &mut G {
        self.groups.get_mut::<G>()
    }

    /// The provider deadlines one request streams with: `httpIdleTimeoutMs` for the wait for the
    /// response headers and each gap between body chunks, and `firstTokenTimeoutMs` for the wait to
    /// the reply's first token.
    pub fn idle_timeout(&self) -> frank_ai::idle::IdleTimeout {
        frank_ai::idle::IdleTimeout::from_millis(self.http_idle_timeout_ms)
            .with_first_token(self.first_token_timeout_ms)
            .with_ping_multiplier(self.http_idle_ping_max_multiplier)
    }

    /// The theme name the look draws with: `theme` as the user set it, with `auto` resolved by the
    /// terminal's own background. Every caller that turns the setting into a theme file goes
    /// through this.
    pub fn theme_name(&self) -> &str {
        let chat = self.get::<chat::ChatSettings>();
        chat_theme::theme_name(&self.theme, &chat.light_theme, &chat.dark_theme)
    }
}

/// What a project with no stored trust decision gets. `Ask` needs a prompt, and print mode has
/// none, so it trusts nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultProjectTrust {
    Ask,
    Always,
    Never,
}

/// How a queue hands its messages to the loop: every queued message at once, or the oldest one per
/// step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueModeSetting {
    All,
    OneAtATime,
}

impl From<QueueModeSetting> for QueueMode {
    fn from(mode: QueueModeSetting) -> Self {
        match mode {
            QueueModeSetting::All => Self::All,
            QueueModeSetting::OneAtATime => Self::OneAtATime,
        }
    }
}

/// The `skillInvocation` setting: what `/skill:name` sends in place of the skill. Maps to
/// `frank_loader::skills::SkillInvocation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillInvocationSetting {
    /// Name, path and description, and the model reads the file with `read skill://<name>`.
    #[default]
    Reference,
    /// The whole SKILL.md body, sent in place of the reference.
    Inline,
}

impl From<SkillInvocationSetting> for frank_loader::skills::SkillInvocation {
    fn from(mode: SkillInvocationSetting) -> Self {
        match mode {
            SkillInvocationSetting::Reference => Self::Reference,
            SkillInvocationSetting::Inline => Self::Inline,
        }
    }
}

/// Where a settings key's value came from: a layer file, the profile whose `[settings]` set it, or
/// the `--config` overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    File(PathBuf),
    Profile(String),
    Overlay,
}

/// The effective settings and, for each key, the origin whose value won.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub settings: Settings,
    sources: BTreeMap<String, Origin>,
    /// The validated built-in layer shared by every load.
    defaults: &'static toml::Table,
    /// The file layers as the load merged them over the built-in defaults, in order. No merged table
    /// is kept, so a run holds no copy of the whole settings table: `rebuild` makes it again.
    files: Arc<[(Origin, toml::Table)]>,
    /// The origin of the project layer in `files`, when the project file was read (a trusted project).
    project: Option<Origin>,
    /// The tables laid over `files` since: profile patches, then any `--config` overlay. The next
    /// `apply_profile` drops them, so a profile laid later replaces an earlier profile's keys.
    laid: Vec<(Origin, toml::Table)>,
    /// One line per unknown key a layer held, which the load dropped.
    pub warnings: Vec<String>,
    project_trusted: bool, // project layer was read: the view is complete for `fx::check_refs`
    /// The lines the last `apply_profile` added, which the next one removes before it lays its own.
    profile_warnings: Vec<String>,
}

/// The agent-scope values a host update sends, and the ids the peer must keep because a dynamic value left them out.
pub struct PortableGlobalSettings {
    pub values: toml::Table,
    pub keep_peer: Vec<String>,
}

impl Loaded {
    /// Projects the agent-scope values from the explicit global files, in load order. Reads raw values so this
    /// machine's environment and command output are not sent: an id whose merged value holds a `!command` or `$VAR`
    /// is left out and listed in `keep_peer`, and `defaultProvider` and `defaultModel` are left out together.
    /// `None` means no global file was read; a file without portable values yields an empty table.
    pub fn portable_global_settings(&self) -> Result<Option<PortableGlobalSettings>> {
        let mut merged = None;
        let mut sources = BTreeMap::new();
        for (origin, _) in &*self.files {
            if Some(origin) == self.project.as_ref() {
                break;
            }
            let Origin::File(path) = origin else { continue };
            let text = fs::read_to_string(path)
                .with_context(|| format!("reading {}", path.display()))?;
            let mut layer = parse_table(path, &text)?;
            drop_unknown_keys(path, &mut layer);
            let merged = merged.get_or_insert_with(toml::Table::new);
            for id in agent_keys() {
                let Some(value) = dotted(&layer, id).cloned() else {
                    continue;
                };
                let parts: Vec<String> = id.split('.').map(str::to_owned).collect();
                merge_into(merged, nest(&parts, value), origin, "", &mut sources);
            }
        }
        Ok(merged.map(|mut values| {
            let mut keep_peer: Vec<String> = agent_keys()
                .filter(|id| {
                    dotted(&values, id).is_some_and(|value| {
                        let mut kept = value.clone();
                        !keep_fragment_value(&mut kept) || kept != *value
                    })
                })
                .map(str::to_owned)
                .collect();
            let pair = ["defaultProvider", "defaultModel"];
            if keep_peer.iter().any(|id| pair.contains(&id.as_str())) {
                for key in pair {
                    if !keep_peer.iter().any(|id| id == key) {
                        keep_peer.push(key.to_owned());
                    }
                }
            }
            for id in &keep_peer {
                remove_dotted(&mut values, id);
            }
            PortableGlobalSettings { values, keep_peer }
        }))
    }

    /// The layer file that set the dotted `key`, or `None` when the built-in default applies, a
    /// profile set it, or the `--config` overlay set it.
    pub fn source(&self, key: &str) -> Option<&Path> {
        match self.sources.get(key)? {
            Origin::File(path) => Some(path.as_path()),
            Origin::Profile(_) | Origin::Overlay => None,
        }
    }

    /// The origin that set the dotted `key`, or `None` when the built-in default applies.
    pub fn origin(&self, key: &str) -> Option<&Origin> {
        self.sources.get(key)
    }

    /// The layer files the load read, in the order it laid them: the `settings.d` files, the global
    /// file, then the project file when it was read.
    pub fn layer_files(&self) -> Vec<PathBuf> {
        self.files
            .iter()
            .filter_map(|(origin, _)| match origin {
                Origin::File(path) => Some(path.clone()),
                _ => None,
            })
            .collect()
    }

    /// The origin of the project's settings file, `None` when the project layer was not read.
    pub fn project_origin(&self) -> Option<&Origin> {
        self.project.as_ref()
    }

    /// The file a save of the dotted `key` writes: the layer file that sets it, or `global_file`
    /// when the built-in default applies. A key a profile or the `--config` overlay set is refused
    /// with the reason, since that layer is laid over every load, except `tools.deny` under a
    /// profile, which the profile adds to the layered list, so a saved entry still applies.
    pub fn write_path<'a>(&'a self, key: &str, global_file: &'a Path) -> Result<&'a Path, String> {
        match self.origin(key) {
            // The profile adds to the layered deny list; a saved entry still applies.
            Some(Origin::Profile(_)) if key == "tools.deny" => Ok(global_file),
            Some(Origin::Profile(profile)) => Err(format!(
                "{key} is set by profile {profile}; edit that profile instead"
            )),
            Some(Origin::Overlay) => Err(format!(
                "{key} is set by the --config overlay of this run; a saved value would not change it"
            )),
            Some(Origin::File(path)) => Ok(path),
            None => Ok(global_file),
        }
    }

    /// Lays each profile's `[settings]` over the layers, in chain order so a later patch wins. A
    /// key that does not validate is dropped and named in `warnings`; the rest still apply. A leaf
    /// that breaks a range rule is ignored and named; the others still apply. With `under_project`,
    /// the project file's layer is laid once more after the patches, so the project's own keys win
    /// over the profile; its `tools.deny` is left out, since the profile already unioned it.
    pub fn apply_profile(&mut self, patches: &[SettingsPatch], under_project: bool) -> Result<()> {
        self.laid.clear();
        let (mut merged, sources) = self.rebuild();
        self.sources = sources;
        // Only the lines an earlier apply added go; the load's lines and the caller's stay.
        let stale = std::mem::take(&mut self.profile_warnings);
        self.warnings.retain(|line| !stale.contains(line));
        let first = self.warnings.len();
        for patch in patches {
            let (mut clean, problems) = validate_patch(patch);
            union_tools_deny(&merged, &mut clean);
            self.warnings.extend(
                problems
                    .into_iter()
                    .map(|problem| format!("warning: {problem}")),
            );
            let origin = Origin::Profile(patch.profile.clone());
            // A range rule can span two keys (login.refreshRequestSecs below login.refreshLockStaleSecs),
            // so the whole patch is checked first. Only when it breaks a rule is each leaf checked on its
            // own, in key order: a leaf that breaks a rule is ignored and named, the others still apply.
            if ranges_hold(&merged, &clean, &origin).is_ok() {
                merge_into(&mut merged, clean.clone(), &origin, "", &mut self.sources);
                self.laid.push((origin, clean));
                continue;
            }
            for (path, value) in leaf_paths(&clean) {
                let dotted = path.join(".");
                let leaf = nest(&path, value);
                if let Err(error) = ranges_hold(&merged, &leaf, &origin) {
                    self.warnings.push(format!(
                        "warning: {}: profile `{}` setting `{dotted}` ignored: {}",
                        patch.file,
                        patch.profile,
                        format!("{error:#}").replace('\n', " ")
                    ));
                    continue;
                }
                merge_into(&mut merged, leaf.clone(), &origin, "", &mut self.sources);
                self.laid.push((origin.clone(), leaf));
            }
        }
        if under_project
            && let Some(origin) = self.project.clone()
            && let Some((_, layer)) = self.files.iter().find(|(file, _)| *file == origin)
        {
            let mut layer = layer.clone();
            if let Some(tools) = layer.get_mut("tools").and_then(toml::Value::as_table_mut) {
                tools.remove("deny");
            }
            merge_into(&mut merged, layer.clone(), &origin, "", &mut self.sources);
            self.laid.push((origin, layer));
        }
        fx::check_refs(&merged, self.project_trusted)?;
        self.settings = Settings::from_table(merged).context("merging settings layers")?;
        factory::apply_factory_defaults(&mut self.settings, &self.sources);
        check_merged(&self.settings)?;
        self.profile_warnings = self.warnings[first..].to_vec();
        Ok(())
    }

    /// Lays the `--config` overlay over the merged layers as their top layer: each key it sets wins
    /// and reports the overlay as its origin. The rebuilt settings keep the run's `activeProfile`.
    pub fn apply_overlay(&mut self, overlay: &SettingsOverlay) -> Result<()> {
        self.laid.push((Origin::Overlay, overlay.table.clone()));
        let (merged, sources) = self.rebuild();
        self.sources = sources;
        let active = self.settings.active_profile.clone();
        self.settings = Settings::from_table(merged).context("merging settings layers")?;
        factory::apply_factory_defaults(&mut self.settings, &self.sources);
        self.settings.active_profile = active;
        check_merged(&self.settings)
    }

    /// Validates the settings as they would be once each `written` file layer holds its new
    /// table, without touching disk or changing `self`, and returns them with their origins.
    pub fn check_candidate(
        &self,
        agent_dir: &Path,
        written: &[(PathBuf, toml::Table)],
    ) -> Result<Self> {
        let mut files: Vec<(Origin, toml::Table)> = self.files.iter().cloned().collect();
        let mut added = Vec::new();
        for (path, table) in written {
            if let Some((_, layer)) = files
                .iter_mut()
                .find(|(origin, _)| matches!(origin, Origin::File(file) if file == path))
            {
                *layer = table.clone();
            } else {
                added.push((path, table));
            }
        }
        let settings_d_dir = agent_dir.join("settings.d");
        for (path, table) in added {
            let pos = if path.parent() == Some(settings_d_dir.as_path()) {
                files
                    .iter()
                    .position(|(origin, _)| match origin {
                        Origin::File(file) if file.parent() == Some(settings_d_dir.as_path()) => {
                            file.file_name() > path.file_name()
                        }
                        _ => true,
                    })
                    .unwrap_or(files.len())
            } else if let Some(project) = &self.project {
                files
                    .iter()
                    .position(|(origin, _)| origin == project)
                    .unwrap_or(files.len())
            } else {
                files.len()
            };
            files.insert(pos, (Origin::File(path.clone()), table.clone()));
        }
        let written_map: BTreeMap<&Path, &toml::Table> = written
            .iter()
            .map(|(path, table)| (path.as_path(), table))
            .collect();
        let mut laid = self.laid.clone();
        for (origin, layer) in files.iter_mut().chain(&mut laid) {
            if let Origin::File(path) = origin
                && let Some(new_table) = written_map.get(path.as_path())
            {
                *layer = (*new_table).clone();
            }
        }
        let mut merged = defaults()?;
        let mut sources = BTreeMap::new();
        for (origin, layer) in files.iter().chain(&laid) {
            merge_into(&mut merged, layer.clone(), origin, "", &mut sources);
        }
        fx::check_refs(&merged, self.project_trusted)?;
        let mut settings = Settings::from_table(merged).context("merging settings layers")?;
        factory::apply_factory_defaults(&mut settings, &sources);
        check_merged(&settings)?;
        task_reviewers::check_on_load(&settings, agent_dir)?;
        Ok(Self {
            settings,
            sources,
            defaults: self.defaults,
            files: files.into(),
            project: self.project.clone(),
            laid,
            warnings: self.warnings.clone(),
            project_trusted: self.project_trusted,
            profile_warnings: self.profile_warnings.clone(),
        })
    }

    /// The effective table (the built-in defaults, then `files`, then `laid`) and the origin of
    /// every key a layer set.
    fn rebuild(&self) -> (toml::Table, BTreeMap<String, Origin>) {
        let mut merged = self.defaults.clone();
        let mut sources = BTreeMap::new();
        for (origin, layer) in self.files.iter().chain(&self.laid) {
            merge_into(&mut merged, layer.clone(), origin, "", &mut sources);
        }
        (merged, sources)
    }

    /// The dotted keys whose value differs between two loads.
    pub fn changed_keys(before: &Self, after: &Self) -> Vec<String> {
        let old = before.leaves();
        after
            .leaves()
            .into_iter()
            .filter(|(key, value)| old.get(key) != Some(value))
            .map(|(key, _)| key)
            .collect()
    }

    pub fn leaves(&self) -> BTreeMap<String, String> {
        let (merged, _) = self.rebuild();
        leaf_paths(&merged)
            .into_iter()
            .map(|(path, value)| (path.join("."), value.to_string()))
            .collect()
    }
}

/// Drops the commands and environment expressions from `value`, keeping sibling table entries, and reports
/// whether the value may be sent: false for a command or expression, for a list holding one, and for a table all of
/// whose entries were dropped. A value that comes back changed held a dropped part.
fn keep_fragment_value(value: &mut toml::Value) -> bool {
    match value {
        toml::Value::String(text) => !text.starts_with('!') && !has_env_expression(text),
        toml::Value::Array(items) => items.iter_mut().all(keep_fragment_value),
        toml::Value::Table(table) => {
            let empty = table.is_empty();
            table.retain(|_, child| keep_fragment_value(child));
            empty || !table.is_empty()
        }
        _ => true,
    }
}

/// Looks for a binding in the same syntax as `env_expand::expand`, without looking it up.
/// Escaped dollars and bangs, and text the expander leaves literal, can still be sent raw.
fn has_env_expression(mut text: &str) -> bool {
    let starts_ident = |byte: &u8| byte.is_ascii_alphabetic() || *byte == b'_';
    while let Some((_, tail)) = text.split_once('$') {
        text = tail;
        if let Some(rest) = tail.strip_prefix(['$', '!']) {
            text = rest;
        } else if let Some((name, rest)) =
            tail.strip_prefix('{').and_then(|tail| tail.split_once('}'))
        {
            let bytes = name.as_bytes();
            if bytes.first().is_some_and(starts_ident)
                && bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            {
                return true;
            }
            text = rest;
        } else if tail.as_bytes().first().is_some_and(starts_ident) {
            return true;
        }
    }
    false
}

/// Every leaf of a table as its key path and value. A table is never a leaf; an array is.
fn leaf_paths(table: &toml::Table) -> Vec<(Vec<String>, toml::Value)> {
    fn walk(
        table: &toml::Table,
        prefix: &mut Vec<String>,
        out: &mut Vec<(Vec<String>, toml::Value)>,
    ) {
        for (key, value) in table {
            prefix.push(key.clone());
            match value {
                toml::Value::Table(child) => walk(child, prefix, out),
                value => out.push((prefix.clone(), value.clone())),
            }
            prefix.pop();
        }
    }
    let mut out = Vec::new();
    walk(table, &mut Vec::new(), &mut out);
    out
}

/// Validates one profile patch leaf by leaf, so one bad key never costs the others. Returns the
/// leaves that pass as a table, and one problem per leaf that does not, naming the profile file,
/// the profile and the key. Strings resolve as a global layer's do.
pub fn validate_patch(patch: &SettingsPatch) -> (toml::Table, Vec<String>) {
    let mut table = patch.table.clone();
    let mut failures = Vec::new();
    resolve_table(
        &mut table,
        Layer::Global,
        shell_timeout(&patch.table),
        &mut failures,
    );
    let file = Path::new(&patch.file);
    let origin = Origin::Profile(patch.profile.clone());
    let mut clean = toml::Table::new();
    let mut problems: Vec<String> = failures
        .into_iter()
        .map(|failure| format!("{}: profile `{}` {failure}", patch.file, patch.profile))
        .collect();
    for (path, value) in leaf_paths(&table) {
        let dotted = path.join(".");
        if dotted == "activeProfile" {
            problems.push(format!(
                "{}: profile `{}` setting `{dotted}` ignored: cannot be set by a profile",
                patch.file, patch.profile
            ));
            continue;
        }
        let mut leaf = nest(&path, value);
        let reason = if !drop_unknown_keys(file, &mut leaf).is_empty() {
            Some("unknown settings key".to_owned())
        } else {
            check_shape(file, &leaf)
                .err()
                .map(|error| format!("{error:#}").replace('\n', " "))
        };
        match reason {
            Some(reason) => problems.push(format!(
                "{}: profile `{}` setting `{dotted}` ignored: {reason}",
                patch.file, patch.profile
            )),
            None => merge_into(&mut clean, leaf, &origin, "", &mut BTreeMap::new()),
        }
    }
    (clean, problems)
}

/// A table holding `value` at the key path `path`, nested one table per key.
fn nest(path: &[String], value: toml::Value) -> toml::Table {
    let mut table = toml::Table::new();
    match path {
        [key] => {
            table.insert(key.clone(), value);
        }
        [key, rest @ ..] => {
            table.insert(key.clone(), toml::Value::Table(nest(rest, value)));
        }
        [] => {}
    }
    table
}

/// Removes from a project layer every key whose registry row says `project_settable: false`, so a
/// trusted project file cannot change a global-only key. `prefix` is the dotted path of `table`.
fn drop_global_only(table: &mut toml::Table, prefix: &str) {
    table.retain(|key, value| {
        let id = if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        };
        if lookup(&id).is_some_and(|meta| !meta.project_settable) { return false }
        if let toml::Value::Table(inner) = value { drop_global_only(inner, &id) }
        true
    });
}

/// Loads the effective settings. A missing file is an empty layer. The project layer is read only
/// when `project_trusted` is true, so an untrusted project cannot change settings. On the safe
/// floor no file is read: the result is the built-in defaults. An unknown key in a layer is
/// dropped and reported in `Loaded::warnings`; every other problem is an error. A project key the
/// registry marks global-only is dropped from the project layer.
pub fn load(global_path: &Path, project_path: &Path, project_trusted: bool) -> Result<Loaded> {
    read(global_path, project_path, project_trusted, Reading::Launch)
}

/// [`load`] and the preflight: reads the layers, merges them over the defaults and checks the result.
fn read(global_path: &Path, project_path: &Path, project_trusted: bool, reading: Reading) -> Result<Loaded> {
    let (global, warnings) = read_global(global_path, reading)?;
    assemble(global_path, global, warnings, project_path, project_trusted, reading)
}

/// A trusted load over `global`, a global-only load of the same `global_path`: its layers and warnings
/// are merged again, not read again, so each global `!command` runs once per load.
pub fn load_over_global(global_path: &Path, global: &Loaded, project_path: &Path) -> Result<Loaded> {
    assemble(global_path, global.files.to_vec(), global.warnings.clone(), project_path, true, Reading::Launch)
}

/// The global layers in merge order (the `settings.d` files, then the global file) and the warnings
/// their reads gave. No layer is read on the safe floor.
fn read_global(global_path: &Path, reading: Reading) -> Result<(Vec<(Origin, toml::Table)>, Vec<String>)> {
    let mut warnings = Vec::new();
    let mut layers = Vec::new();
    if !crate::safe::active() {
        for file in settings_d::settings_d_files(global_path)? {
            if let Some((file, layer)) = read_layer(&file, Layer::Global, reading, &mut warnings, true)? {
                layers.push((Origin::File(file), layer));
            }
        }
        if let Some((file, layer)) = read_layer(global_path, Layer::Global, reading, &mut warnings, true)? {
            layers.push((Origin::File(file), layer));
        }
    }
    Ok((layers, warnings))
}

/// Merges the global `layers`, then the project layer when it is trusted and the safe floor is off,
/// over the built-in defaults, and checks the result.
fn assemble(
    global_path: &Path,
    global: Vec<(Origin, toml::Table)>,
    mut warnings: Vec<String>,
    project_path: &Path,
    project_trusted: bool,
    reading: Reading,
) -> Result<Loaded> {
    let defaults = defaults_ref()?;
    let mut merged = defaults.clone();
    let mut sources = BTreeMap::new();
    let mut layers = global;
    let mut project = None;
    if !crate::safe::active() && project_trusted && let Some((file, mut layer)) = read_layer(project_path, Layer::Project, reading, &mut warnings, true)? {
        drop_global_only(&mut layer, "");
        project = Some(Origin::File(file.clone()));
        layers.push((Origin::File(file), layer));
    }
    for (origin, layer) in &layers {
        merge_into(&mut merged, layer.clone(), origin, "", &mut sources);
    }
    let refs = fx::check_refs(&merged, project_trusted);
    match (reading, layers.first()) {
        (Reading::Preflight, Some((Origin::File(file), _))) => refs.with_context(|| format!("invalid settings in {}", file.display()))?,
        _ => refs?,
    }
    let mut settings = Settings::from_table(merged).context("merging settings layers")?;
    factory::apply_factory_defaults(&mut settings, &sources);
    match reading {
        Reading::Launch => check_merged(&settings)?,
        // `check_merged` adds rules that the project layer's rows can satisfy.
        Reading::Preflight => check_ranges(&settings)?,
    }
    if let Some(agent_dir) = global_path.parent() {
        task_reviewers::check_on_load(&settings, agent_dir)?;
    }
    Ok(Loaded {
        settings,
        sources,
        defaults,
        files: layers.into(),
        project,
        laid: Vec::new(),
        warnings,
        project_trusted,
        profile_warnings: Vec::new(),
    })
}

/// Checks one settings file the way a launch reads it, whatever the safe floor says, except that
/// an unknown key is an error here. Returns the file read (`path`, or its `.yaml` or `.yml` twin),
/// or `None` when there is none.
pub fn check_file(path: &Path, layer: Layer) -> Result<Option<PathBuf>> {
    let Some((file, _)) = layer_text(path)? else {
        return Ok(None);
    };
    let mut problems = Vec::new();
    read_layer(path, layer, Reading::Launch, &mut problems, false)?;
    ensure!(problems.is_empty(), "{}", problems.join("\n"));
    Ok(Some(file))
}

/// Sets `theme` to the `--theme` override when one is set. Call it on the merged layer a chat
/// shows, never on the global-only layer, which `/settings` writes back to the file.
pub fn apply_theme_override(settings: &mut Settings) {
    if let Some(theme) = theme_override() {
        settings.theme = theme;
    }
}

/// The flag aliases `--alias <name>` resolves, from the `[aliases]` table of the agent directory's
/// `settings.toml`. No project layer is read, so an alias means the same thing in every directory
/// and no untrusted project can decide which flags a launch gets.
pub fn aliases() -> Result<BTreeMap<String, Vec<String>>> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
    let agent_dir = frank_config::app::process_agent_dir(&app)?;
    let global_file = agent_dir.join(FILE);
    let loaded = load(&global_file, &global_file, false)?;
    Ok(loaded.settings.aliases)
}

/// Applies the per-run overrides. The `--config` overlay goes over both the resolved layer and the
/// global-only layer, so `config show` lists what a run loads. `--tui-mode` sets the chat's screen
/// on the resolved layer. `--theme` goes over the resolved layer only and keeps the last word over
/// any layer. It must run after the profile patches and before the preset defaults, because the
/// overlay rebuilds the typed settings from the merged layers.
pub fn apply_run_overrides(loaded: &mut Loaded, global_only: &mut Loaded) -> Result<()> {
    if let Some(overlay) = config_override() {
        loaded.apply_overlay(&overlay)?;
        global_only.apply_overlay(&overlay)?;
    }
    if let Some(mode) = overrides::tui_mode_override() {
        loaded.settings.get_mut::<chat::ChatSettings>().tui_mode = mode;
    }
    apply_theme_override(&mut loaded.settings);
    Ok(())
}

/// Settings keys the caller changed, by dotted path, with their new values, and why.
#[derive(Debug, Default)]
pub struct Edit {
    modified: BTreeMap<Vec<String>, toml::Value>,
    /// The writer's reason, for every key of the edit.
    why: Option<String>,
}

impl Edit {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, key: &'static str, value: impl Into<toml::Value>) {
        self.modified
            .insert(key.split('.').map(str::to_owned).collect(), value.into());
    }

    /// Same as [`set`] for a key the caller built, such as `task.presets.<name>`.
    pub fn set_owned(&mut self, key: String, value: impl Into<toml::Value>) {
        self.modified
            .insert(key.split('.').map(str::to_owned).collect(), value.into());
    }

    /// Same as [`set_owned`] for a key given as its path segments, so a segment that holds a `.`, such
    /// as a preset named `review.fast`, stays one key.
    pub fn set_segments(&mut self, path: Vec<String>, value: impl Into<toml::Value>) {
        self.modified.insert(path, value.into());
    }

    /// Records `why` the keys change: a comment line above each row, and the change log's `why`. A
    /// blank text is no reason.
    pub fn set_why(&mut self, why: &str) {
        self.why = Some(why.trim()).filter(|why| !why.is_empty()).map(str::to_owned);
    }

    /// Folds `other` into this edit: same-key values in `other` win, and so does its reason.
    pub fn merge(&mut self, other: Edit) {
        self.modified.extend(other.modified);
        self.why = other.why.or(self.why.take());
    }

    /// Sets `key` to the string list `entries`.
    pub fn set_list(&mut self, key: &'static str, entries: &[String]) {
        self.set(
            key,
            toml::Value::Array(
                entries
                    .iter()
                    .cloned()
                    .map(toml::Value::String)
                    .collect(),
            ),
        );
    }
}

/// The maker of a write made in this process, as the change log names it: a lane tool names its lane
/// (`agent lane:<id>`, or `agent session:<stem>` / `agent`), a chat's tool names its transcript
/// (`agent chat:<stem>`). Otherwise a person made it: `user <place>` when `place` is given (`user` when
/// it is empty).
pub fn who_here(place: &str) -> String {
    let who = writeback::maker();
    if who == "user" && !place.is_empty() {
        format!("user {place}")
    } else {
        who
    }
}

/// The maker of a write a person made at `place`, in the chat `chat` when one is given, as the change
/// log names it: `user <place> chat:<id>`.
pub fn who_user(place: &str, chat: Option<&str>) -> String {
    let mut who = if place.is_empty() {
        "user".to_owned()
    } else {
        format!("user {place}")
    };
    if let Some(chat) = chat {
        who.push_str(" chat:");
        who.push_str(chat);
    }
    who
}

/// Writes the modified keys into the layer file at `path`. Only the touched keys change: every
/// other key, comment, blank line and table keeps its text and its place. The result is validated
/// as a settings layer before anything is written.
pub fn save_scope(path: &Path, edit: &Edit) -> Result<()> {
    save_scope_by(path, edit, &who_here(""))
}

/// [`save_scope`] that names `who` in the change log instead of this process.
pub fn save_scope_by(path: &Path, edit: &Edit, who: &str) -> Result<()> {
    writeback::save_scope_by(path, edit, who)
}

/// [`write_value`] for a writer that names its own maker in the change log.
pub fn write_value_as(path: &Path, id: &str, text: &str, who: &str) -> Result<()> {
    save_scope_by(path, &value_edit(id, text)?, who)
}

/// The text [`save_scope`] would leave in `path` when it holds `current` (`None` for no file), with
/// the same checks and errors. Nothing is read or written.
pub fn edited_text(path: &Path, current: Option<&str>, edit: &Edit) -> Result<String> {
    writeback::edited_text(path, current, edit)
}

/// Writes `text` as the value of the registry key `id` in the layer file at `path`, parsed as the
/// key's type. The one typed scalar writer for a settings key: the settings picker and the inbox
/// call it.
pub fn write_value(path: &Path, id: &str, text: &str) -> Result<()> {
    save_scope(path, &value_edit(id, text)?)
}

/// The raw string entries of the list setting `id` in the layer file `path` resolves to, as the
/// file spells them (`$VAR` bindings and leading `~/` unexpanded), or the empty list when the file
/// or key is absent. A value that is not a list of strings is an error.
pub fn raw_string_list(path: &Path, id: &str) -> Result<Vec<String>> {
    writeback::raw_string_list(path, id)
}

/// [`save_scope`] whose layer validation checks `panel.projectsFolders` against `resolved_roots`
/// instead of the raw entries the file spells. A raw entry such as `$HOME/legacy` is valid at
/// launch after resolution but not as raw text; the caller's load already resolved it, so the
/// write neither refuses it nor runs a `!command` entry again. Every other key is validated as
/// written.
pub fn save_scope_with_project_roots(
    path: &Path,
    edit: &Edit,
    resolved_roots: &[String],
) -> Result<()> {
    writeback::save_scope_with_project_roots(path, edit, resolved_roots, &who_here(""))
}

/// [`write_value_as`] that returns once the new file is renamed into place: the caller flushes its
/// directory with [`DirFlush::run`] before it says the value is saved.
pub fn write_value_deferred(path: &Path, id: &str, text: &str, who: &str) -> Result<DirFlush> {
    let Some((keys, value)) = value_edit(id, text)?.modified.pop_first() else {
        return Ok(DirFlush::default());
    };
    writeback::save_key_deferred(path, keys, value, who)
}

/// Removes the registry key `id` from the layer file at `path`, so the layer below or the built-in
/// default applies. The rest of the file keeps its text, the comments above the key included, while
/// the key's end-of-line comment and its `# why` line go with it. The result is checked as a layer before
/// anything is written, as in [`save_scope`]. A YAML layer is refused, and so is a file that does not
/// hold the key under this name; neither is touched.
pub fn remove_value(path: &Path, id: &str) -> Result<()> {
    remove_value_by(path, id, &who_here(""))
}

/// [`remove_value`] that names `who` in the change log instead of this process.
pub fn remove_value_by(path: &Path, id: &str, who: &str) -> Result<()> {
    writeback::remove_value_by(path, id, who)
}

/// Switches `provider` on or off in the global layer at `path`: on removes it from `disabledProviders` and, where
/// the list is in use, lists it in `enabledProviders`; off does the reverse. Returns whether either list changed, so
/// a provider already in that state writes nothing. A file without an `enabledProviders` key gets one on a switch
/// on only when `list_when_unset` is set; `off` ignores the flag. An explicit `[]` is never seeded.
pub fn set_provider_switch(
    path: &Path,
    provider: &str,
    on: bool,
    account_providers: &[String],
    list_when_unset: bool,
) -> Result<bool> {
    writeback::set_provider_switch(
        path,
        provider,
        on,
        account_providers,
        list_when_unset,
        &who_here(""),
    )
}

/// `text` (a TOML file's text) with the value at the table path `keys` set to `value`, a string or a list
/// of strings. The other keys, comments and formatting keep their text.
pub fn set_text_value(text: &str, keys: &[&str], value: &toml::Value) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|error| format!("invalid TOML: {error}"))?;
    let (last, parents) = keys.split_last().ok_or_else(|| "no key to set".to_owned())?;
    let path = keys.join(".");
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for &key in parents {
        table = table
            .get_mut(key)
            .and_then(toml_edit::Item::as_table_like_mut)
            .ok_or_else(|| format!("no `{path}` table to set"))?;
    }
    let slot = table
        .get_mut(last)
        .and_then(toml_edit::Item::as_value_mut)
        .ok_or_else(|| format!("`{path}` has no value to set"))?;
    let decor = slot.decor().clone();
    let mut next = match value {
        toml::Value::String(text) => toml_edit::Value::from(text.as_str()),
        toml::Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| format!("`{path}` takes only strings"))?;
                array.push(text);
            }
            toml_edit::Value::Array(array)
        }
        _ => return Err(format!("`{path}` must be a string or a list of strings")),
    };
    *next.decor_mut() = decor;
    *slot = next;
    Ok(doc.to_string())
}

/// Turns shipped remote providers (auth not `none`, e.g. anthropic, openai, xai) off unless
/// `enabledProviders` lists them. A provider whose auth is `none` (ollama, lm-studio, llama.cpp) stays
/// on: it has no key and no remote host, and a fixture chat starts on one. When `allowlist_explicit`
/// is false (no settings layer and no profile set `enabledProviders`), a provider named by one of
/// `kept_providers` stays on: an account row (`accounts::provider_ids`), a catalog credential
/// env var set and non-empty (`frank_ai::catalog::providers_with_env_credential`) or a provider whose
/// own-login model row's credentialCommand resolves to a usable credential puts the provider
/// in that list. An explicit `enabledProviders = []` still turns every remote provider off.
/// The layer file is not written and `enabled_providers` is not seeded.
pub fn apply_preset_defaults_keeping(
    agent_dir: &Path,
    settings: &mut Settings,
    allowlist_explicit: bool,
    kept_providers: &[String],
) -> Result<()> {
    for provider in frank_ai::catalog::providers(agent_dir)? {
        if provider.auth == frank_ai::catalog::AuthKind::None {
            continue;
        }
        if settings.enabled_providers.contains(&provider.id) {
            continue;
        }
        if !allowlist_explicit && kept_providers.contains(&provider.id) {
            continue;
        }
        if !settings.disabled_providers.contains(&provider.id) {
            settings.disabled_providers.push(provider.id);
        }
    }
    Ok(())
}

/// Replaces one row of a table-valued setting in the layer file at `path`, or removes the row when
/// `value` is `None`. Comments and order are kept as in `save_scope`, and the result is validated
/// the same way, so a bad row writes nothing.
pub fn save_table_row(path: &Path, id: &str, row: &str, value: Option<&str>) -> Result<()> {
    save_table_row_by(path, id, row, value, &who_here(""))
}

/// [`save_table_row`] that names `who` in the change log instead of this process.
pub fn save_table_row_by(
    path: &Path,
    id: &str,
    row: &str,
    value: Option<&str>,
    who: &str,
) -> Result<()> {
    writeback::save_table_row_by(path, id, row, value, who)
}

/// Writes several table rows, each `(file, id, row, value)`, as one change that names `who` in the
/// change log: every file's lock is held before the first write.
pub fn save_table_rows(rows: &[(&Path, &str, &str, Option<&str>)], who: &str) -> Result<()> {
    writeback::save_table_rows(rows, who)
}

/// Replaces the sub-table `row` of the table-valued setting `id` in the layer file at `path`, or
/// removes it when `entry` is `None`. The entry is written as its own `[id.row]` table, and the
/// rest of the file keeps its text, as in `save_table_row`.
pub fn save_table_entry(
    path: &Path,
    id: &str,
    row: &str,
    entry: Option<toml::Table>,
) -> Result<()> {
    save_table_entry_by(path, id, row, entry, &who_here(""))
}

/// [`save_table_entry`] that names `who` in the change log instead of this process.
pub fn save_table_entry_by(
    path: &Path,
    id: &str,
    row: &str,
    entry: Option<toml::Table>,
    who: &str,
) -> Result<()> {
    writeback::save_table_entry_by(path, id, row, entry, who)
}

/// The built-in settings layer: `settings-defaults.toml`, with each group's own defaults laid under
/// its key. Parsed once per process: the text is compiled in, and parsing it on every settings load
/// was 10% of the daemon's event-loop time while lanes spawned (2026-11-01 profile).
pub fn defaults() -> Result<toml::Table> {
    defaults_ref().cloned()
}

/// [`defaults`] borrowed, for a caller that only reads the table.
fn defaults_ref() -> Result<&'static toml::Table> {
    static DEFAULTS: LazyLock<Result<toml::Table, String>> = LazyLock::new(|| {
        let mut table: toml::Table = toml::from_str(DEFAULTS_TOML)
            .map_err(|error| format!("parsing assets/config/settings-defaults.toml: {error}"))?;
        Settings::lay_group_defaults(&mut table)
            .map_err(|error| format!("parsing a settings group's built-in defaults: {error:#}"))?;
        Ok(table)
    });
    DEFAULTS.as_ref().map_err(anyhow::Error::msg)
}

/// The layer `text` resolves in. A leading `!command` runs in the global layer only; a project
/// layer's command stays inert and resolves to the empty string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer { Global, Project }

/// True when `source` is `nominal` or its `.yaml`/`.yml` twin: a path compare only, no disk read.
pub fn is_layer_of(source: &Path, nominal: &Path) -> bool { source == nominal || source == nominal.with_extension("yaml") || source == nominal.with_extension("yml") }
/// The existing layer `path` resolves to (exact, else `.yaml`, else `.yml`), else `path` itself; a read error propagates.
pub fn try_resolved_layer_path(path: &Path) -> std::io::Result<PathBuf> { Ok(layer_text(path).map_err(|e| io::Error::other(format!("{e:#}")))?.map(|(f, _)| f).unwrap_or_else(|| path.to_path_buf())) }
/// The layer file that exists and its text: `path` itself, else the same stem with a `.yaml` or
/// `.yml` extension, so a layer can be written in either format. `None` when none of the three exists.
pub(crate) fn layer_text(path: &Path) -> Result<Option<(PathBuf, String)>> {
    let candidates = [
        path.to_owned(),
        path.with_extension("yaml"),
        path.with_extension("yml"),
    ];
    for candidate in candidates {
        match fs::read_to_string(&candidate) {
            Ok(text) => return Ok(Some((candidate, text))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", candidate.display()));
            }
        }
    }
    Ok(None)
}

/// Settings keys removed with no replacement, each with the guidance a stale file gets instead of a bare unknown-key refusal and the key's old shipped default as TOML text: a file still holding that default is ignored (the key is removed, no warning), any other value is refused.
const REMOVED_KEYS: &[(&str, &str, &str)] = &[
    ("gate.frankBin", "a gate run builds frank from the head clone", "\"\""),
    ("task.reviewers", "use task.panels.reviewer (one lane per entry)", "[]"),
    ("review.fanoutCount", "use task.panels.reviewer (one lane per entry)", "2"),
    ("build.remote.pauseFile", "a machine is paused with `frank balance pause <machine> --builds`", "\"\""),
    ("land.gateCommand", "frank land never ran it; the green record from `frank-factory gate` replaced it", "[]"),
    ("sessionSearch.liveSecs", "transcripts are indexed in sessions.sqlite by the archive pass; there is no live-file window", "60"),
    ("sessionSearch.retrySecs", "a failed catch-up is retried by the next archive pass; there is no retry window", "60"),
    ("sessionSearch.dbPath", "the search index is in sessions.sqlite; there is no separate search file", "\"\""),
    ("lanes.reclaimNamedMinutes", "a report or brief no longer keeps an ended lane's folder", "1440"),
];

/// Removes the value at the dotted `id` from `table`, if it is there, and prunes any parent
/// table it leaves empty, so a layer holding only the removed key stays empty.
fn remove_dotted(table: &mut toml::Table, id: &str) {
    match id.split_once('.') {
        None => {
            table.remove(id);
        }
        Some((head, rest)) => {
            if let Some(toml::Value::Table(child)) = table.get_mut(head) {
                remove_dotted(child, rest);
                if child.is_empty() { table.remove(head); }
            }
        }
    }
}

/// The timeout a layer's `!command` values run under: its own `shellCommandTimeoutMs`, or the
/// default.
fn shell_timeout(table: &toml::Table) -> Duration {
    Duration::from_millis(
        table
            .get("shellCommandTimeoutMs")
            .and_then(toml::Value::as_integer)
            .and_then(|ms| u64::try_from(ms).ok())
            .unwrap_or(default_shell_timeout_ms()),
    )
}

/// The default `shellCommandTimeoutMs`, read from the embedded defaults so the file stays the one
/// place a default lives.
fn default_shell_timeout_ms() -> u64 {
    defaults()
        .ok()
        .and_then(|defaults| {
            defaults
                .get("shellCommandTimeoutMs")
                .and_then(toml::Value::as_integer)
                .and_then(|ms| u64::try_from(ms).ok())
        })
        .unwrap_or(10_000)
}

/// Parses one layer's text. A `.yaml` or `.yml` name reads YAML, every other name TOML.
pub fn parse_table(path: &Path, text: &str) -> Result<toml::Table> {
    let yaml = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("yaml") || extension.eq_ignore_ascii_case("yml")
        });
    if yaml {
        let value: serde_json::Value =
            serde_yaml::from_str(text).with_context(|| format!("parsing {}", path.display()))?;
        // A file with no key (empty, or only comments) parses to null.
        if value.is_null() {
            return Ok(toml::Table::new());
        }
        let toml_text =
            toml::to_string(&value).with_context(|| format!("parsing {}", path.display()))?;
        return toml::from_str(&toml_text).with_context(|| format!("parsing {}", path.display()));
    }
    toml::from_str(text).with_context(|| format!("parsing {}", path.display()))
}

/// Checks a parsed layer against the defaults: no unknown key, no wrong type, and a value inside
/// the range the runtime needs. A layer holds a subset of the keys, so it cannot be checked alone.
/// The shape of one layer over the built-in defaults: counts, enum values, patterns and value
/// types. The range rules are not checked here; they span keys and are checked against the merged
/// layers (`check_ranges`, `ranges_hold`).
fn check_shape(path: &Path, layer: &toml::Table) -> Result<Settings> {
    check_counts(path, layer)?;
    check_enum_values(path, layer)?;
    check_patterns(path, layer)?;
    fx::check(path, layer)?;
    panel::check_tabs(path, layer)?;
    panel::check_hud_tabs(path, layer)?;
    panel::check_settings_rows(path, layer)?;
    panel::check_cycle(path, layer)?;
    let mut merged = defaults()?;
    merge_into(&mut merged, layer.clone(), &Origin::File(path.to_owned()), "", &mut BTreeMap::new());
    Settings::from_table(merged).with_context(|| format!("invalid settings in {}", path.display()))
}

pub(crate) fn check_layer(path: &Path, layer: &toml::Table) -> Result<()> {
    let settings = check_shape(path, layer)?;
    check_ranges(&settings).with_context(|| format!("invalid settings in {}", path.display()))?;
    Ok(())
}

/// Whether `check_ranges` passes once `layer` is laid over `base`, as the load would see it.
fn ranges_hold(base: &toml::Table, layer: &toml::Table, origin: &Origin) -> Result<()> {
    let mut merged = base.clone();
    merge_into(&mut merged, layer.clone(), origin, "", &mut BTreeMap::new());
    let settings = Settings::from_table(merged).context("merging settings layers")?;
    check_merged(&settings)
}

/// Environment names a settings `$VAR` may expand. Every other name resolves the whole value to
/// the empty string, so a project layer cannot read arbitrary environment values through a
/// setting. Frank's own variables are always allowed, with a `TEST_FRANK_` prefix for tests.
pub const ENV_ALLOWLIST: &[&str] = &["HOME", "PATH", "USER", "SHELL", "TERM", "TMPDIR", "LANG"];

/// True when a settings value may expand `name`.
pub fn env_allowed(name: &str) -> bool {
    ENV_ALLOWLIST.contains(&name) || name.starts_with("FRANK_") || name.starts_with("TEST_FRANK_")
}

/// Resolves every string leaf of one layer. `!command` runs only in the global layer. A failed
/// command resolves its value to the empty string and pushes one line naming the top-level key.
fn resolve_table(
    table: &mut toml::Table,
    layer: Layer,
    timeout: Duration,
    failures: &mut Vec<String>,
) {
    for (key, value) in table.iter_mut() {
        resolve_value(value, key, layer, timeout, failures);
    }
}

fn resolve_value(
    value: &mut toml::Value,
    key: &str,
    layer: Layer,
    timeout: Duration,
    failures: &mut Vec<String>,
) {
    match value {
        toml::Value::String(text) => match resolve(text, layer, timeout) {
            Ok(resolved) => *text = resolved,
            Err(reason) => {
                failures.push(format!("`{key}` !command failed: {reason}"));
                text.clear();
            }
        },
        toml::Value::Array(items) => {
            for item in items {
                resolve_value(item, key, layer, timeout, failures);
            }
        }
        toml::Value::Table(table) => {
            for (_, child) in table.iter_mut() {
                resolve_value(child, key, layer, timeout, failures);
            }
        }
        _ => {}
    }
}

/// Resolves one settings value: a leading `!command` runs through the shell in the global layer
/// and resolves to the empty string in a project layer, then `$VAR` and `${VAR}` expand for
/// [`ENV_ALLOWLIST`] names. `$$` and `\!` stay literal. A missing or empty binding, or a refused
/// name, resolves the whole value to the empty string, as pi's `resolve-config-value` does. A
/// `!command` that fails returns `Err` with the reason; the caller decides how to report it.
pub fn resolve(text: &str, layer: Layer, timeout: Duration) -> Result<String, String> {
    if let Some(rest) = text.strip_prefix("\\!") {
        return Ok(format!("!{}", expand(rest)));
    }
    if let Some(command) = text.strip_prefix('!') {
        return match layer {
            Layer::Global => run_shell(command, None, timeout),
            Layer::Project => Ok(String::new()),
        };
    }
    Ok(expand(text))
}

/// Runs a `!command` through `/bin/bash -c`, else `bash` on PATH, else `sh -c`, in its own process
/// group, in `dir` when one is given.
/// Stdout is trimmed and stderr is dropped. A successful run returns `Ok` with the stdout,
/// which may be empty. A spawn failure, a non-zero exit, a timeout or a wait failure returns `Err`
/// with the reason. The command never reads stdin. At the deadline the whole group is killed and
/// the call returns at once, so a grandchild holding the pipe cannot stretch it. Draining stdout
/// after the shell exits is bounded by the same deadline: at it the read end is closed and the
/// value resolves to the empty string with the timeout warning.
pub fn run_shell(
    command: &str,
    dir: Option<&Path>,
    timeout: Duration,
) -> Result<String, String> {
    use std::io::Read;

    let spawn = |shell: &str| {
        use std::os::unix::process::CommandExt;
        let mut child = Command::new(shell);
        child
            .arg("-c")
            .arg(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        if let Some(dir) = dir {
            child.current_dir(dir);
        }
        child.spawn()
    };
    let shell = if Path::new("/bin/bash").exists() {
        "/bin/bash"
    } else if Command::new("bash")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
    {
        "bash"
    } else {
        "sh"
    };
    let mut child = spawn(shell).map_err(|error| format!("spawn failed: {error}"))?;
    let deadline = Instant::now() + timeout;
    // Drain stdout from a thread while the child runs. Reading only after exit deadlocks as soon as
    // the command writes more than the pipe buffer: the child blocks in write and never exits. The
    // pipe is non-blocking and the thread stops at the same deadline, so a grandchild that outlives
    // the shell holding stdout open cannot stretch the call: at the deadline the thread drops the
    // pipe and ends without sending.
    let pipe = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::ErrorKind;
        use std::os::unix::io::AsRawFd;
        if let Some(mut pipe) = pipe {
            // SAFETY: fcntl reads and sets the status flags of the pipe's open descriptor, as
            // `frank-machine`'s pipe drain does. Best effort: the caller's receive is bounded by
            // the deadline either way.
            let fd = pipe.as_raw_fd();
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            // Failure leaves the pipe blocking: the read below could then never
            // observe the deadline, so exit the thread (dropping the pipe) instead
            // of leaking it blocked in read.
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
                return;
            }
            let mut bytes: Vec<u8> = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(String::from_utf8(bytes).unwrap_or_default());
                        return;
                    }
                    Ok(n) => {
                        bytes.extend_from_slice(&buf[..n]);
                        if Instant::now() >= deadline {
                            return;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        let now = Instant::now();
                        if now >= deadline {
                            return;
                        }
                        // Wait for readability or the deadline, whichever comes first.
                        // SAFETY: pollfd names only this pipe's fd; timeout is the
                        // remaining time clamped to the poll timeout range.
                        let remaining = deadline - now;
                        let ms = remaining.as_millis().min(i32::MAX as u128) as i32;
                        let mut pfd = libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        let ready = unsafe { libc::poll(&mut pfd, 1, ms) };
                        if ready == 0 {
                            return;
                        }
                    }
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(_) => {
                        let _ = tx.send(String::new());
                        return;
                    }
                }
            }
        }
        let _ = tx.send(String::new());
    });
    let group = child.id() as libc::pid_t;
    let kill_group = || {
        // SAFETY: killpg only signals the group the child leads; it touches no memory.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                kill_group();
                // The drain is bounded by the same deadline: a grandchild still holding stdout
                // open must not stretch the call past it.
                let text =
                    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                        Ok(text) => text,
                        Err(_) => {
                            return Err(format!("timed out after {} ms", timeout.as_millis()));
                        }
                    };
                if !status.success() {
                    return Err(format!("exited with {status}"));
                }
                return Ok(text.trim().to_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_group();
                    let _ = child.wait();
                    return Err(format!("timed out after {} ms", timeout.as_millis()));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                kill_group();
                let _ = child.wait();
                return Err(format!("wait failed: {error}"));
            }
        }
    }
}

/// The `--config` overlay: a settings layer read the way `settings.toml` is, holding only the
/// `[bash]`, `[chat]` and `[panel]` tables. Its keys are the settings registry's, so it takes every
/// key of those tables that the settings layers take. `Loaded::apply_overlay` merges it as the top
/// layer of a run, and `frank config show --overlay <file>` merges the same file.
#[derive(Debug, Clone)]
pub struct SettingsOverlay {
    table: toml::Table,
}

/// The tables a `--config` overlay may hold. A table named anything else is an error. 9.4c restores
/// bash, chat and panel, as the old settings.rs did.
const OVERLAY_TABLES: &[&str] = &["bash", "chat", "panel"];

impl SettingsOverlay {
    /// Reads and checks an overlay file. It is read as a project file is, so a `!command` stays
    /// inert and the overlay runs no command. An unknown key, or a value the layer check refuses, is
    /// an error naming the file and key, as it is in a settings file.
    pub fn read(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading overlay {}", path.display()))?;
        let mut failures = Vec::new();
        let table = parse_layer(path, &text, Layer::Project, Reading::Launch, &mut failures, false)?;
        ensure!(
            failures.is_empty(),
            "invalid overlay in {}: {}",
            path.display(),
            failures.join("; ")
        );
        if let Some(name) = table
            .keys()
            .find(|name| !OVERLAY_TABLES.contains(&name.as_str()))
        {
            bail!(
                "invalid overlay in {}: `{name}` is not an overlay table; an overlay takes [bash], [chat] and [panel]",
                path.display()
            );
        }
        Ok(Self { table })
    }
}

/// The checks of the merged layers: the range rules, and the references one layer alone cannot settle.
fn check_merged(settings: &Settings) -> Result<()> {
    check_ranges(settings)?;
    experiments::check_presets(settings)
}

/// A zero timeout leaves an extension hook or an eval cell no time to run, so the load refuses it
/// and names the key.
fn check_ranges(settings: &Settings) -> Result<()> {
    ensure!(
        settings.shell_command_timeout_ms >= 1,
        "shellCommandTimeoutMs must be at least 1, got 0"
    );
    gate::check_identity(&settings.get::<gate::GateSettings>().identity)?; bash::check(settings)?;
    devices::check(settings)?;
    repos::check(settings)?;
    remote::check(settings)?;
    build::check(settings)?;
    balance::check(settings)?;
    task::check(settings)?;
    priority::check(settings)?;
    experiments::check(settings)?;
    lanes_check::check(settings)?;
    chan::check(settings.get::<chan::ChanSettings>())?;
    land::check(settings)?;
    inbox::check(settings)?;
    msg::check(settings)?;
    panel::check(settings)?;
    actions::check(settings)?;
    let daemon = settings.get::<daemon::DaemonSettings>();
    ensure!(
        daemon.reload_ready_secs >= 1,
        "daemon.reloadReadySecs must be at least 1, got {}",
        daemon.reload_ready_secs
    );
    ensure!(
        daemon.service_restart_secs >= 1,
        "daemon.serviceRestartSecs must be at least 1, got {}",
        daemon.service_restart_secs
    );
    ensure!(
        settings.get::<addr::AddrSettings>().history_messages >= 1,
        "addr.historyMessages must be at least 1, got {}",
        settings.get::<addr::AddrSettings>().history_messages
    );
    ensure!(
        settings.get::<backup::BackupSettings>().sqlite_timeout_secs >= 1,
        "backup.sqliteTimeoutSecs must be at least 1, got {}",
        settings.get::<backup::BackupSettings>().sqlite_timeout_secs
    );
    ensure!(
        settings.get::<backup::BackupSettings>().sqlite_step_pages >= 1,
        "backup.sqliteStepPages must be at least 1, got {}",
        settings.get::<backup::BackupSettings>().sqlite_step_pages
    );
    ensure!(
        settings.get::<eval::ExtensionsSettings>().hook_timeout_ms > 0,
        "extensions.hookTimeoutMs must be at least 1, got 0"
    );
    ensure!(
        settings.get::<eval::EvalSettings>().cell_timeout_secs > 0,
        "eval.cellTimeoutSecs must be at least 1, got 0"
    );
    {
        let mcp = settings.get::<mcp::McpSettings>();
        let refresh = mcp.oauth_refresh_timeout_secs;
        let lock_wait = mcp.oauth_lock_wait_secs;
        ensure!(
            refresh < lock_wait,
            "mcp.oauthRefreshTimeoutSecs ({refresh}) must be less than mcp.oauthLockWaitSecs ({lock_wait}): a refresh that uses its whole budget would expire a waiting process's lock wait at the same instant"
        );
    }
    ensure!(
        settings.get::<tool_tuning::FindToolSettings>().window_lines >= 1,
        "find.windowLines must be at least 1, got 0"
    );
    ensure!(
        settings.get::<tool_tuning::FindToolSettings>().read_concurrency >= 1,
        "find.readConcurrency must be at least 1, got 0"
    );
    ensure!(
        settings.get::<curation::CurationSettings>().find_cap >= 1,
        "curation.findCap must be at least 1, got 0"
    );
    ensure!(
        settings.get::<proxy::ProxySettings>().read_timeout_secs >= 1,
        "proxy.readTimeoutSecs must be at least 1, got 0"
    );
    ensure!(
        settings.get::<proxy::ProxySettings>().write_timeout_secs >= 1,
        "proxy.writeTimeoutSecs must be at least 1, got 0"
    );
    ensure!(
        settings.get::<relay::RelaySettings>().relay_max_in_flight >= 1,
        "relay.maxInFlight must be at least 1, got 0"
    );
    ensure!(
        settings.get::<tripwire::TripwireSettings>().baseline_hours >= 1,
        "tripwire.baselineHours must be at least 1, got 0"
    );
    ensure!(
        settings.get::<tripwire::TripwireSettings>().min_samples >= 1,
        "tripwire.minSamples must be at least 1, got 0"
    );
    ensure!(
        settings.get::<tripwire::TripwireSettings>().confirm_windows >= 1,
        "tripwire.confirmWindows must be at least 1, got 0"
    );
    ensure!(
        settings.get::<memory::MemorySettings>().recall_limit >= 1,
        "memory.recallLimit must be at least 1, got {}",
        settings.get::<memory::MemorySettings>().recall_limit
    );
    ensure!(
        settings.get::<memory::MemorySettings>().resume_entries >= 1,
        "memory.resumeEntries must be at least 1, got {}",
        settings.get::<memory::MemorySettings>().resume_entries
    );
    ensure!(
        (0.0..=1.0).contains(&settings.get::<memory::MemorySettings>().dedupe_overlap),
        "memory.dedupeOverlap must be between 0 and 1, got {}",
        settings.get::<memory::MemorySettings>().dedupe_overlap
    );
    ensure!(
        settings.get::<panel::PanelSettings>().read_timeout_secs >= 1,
        "panel.readTimeoutSecs must be at least 1, got 0"
    );
    ensure!(
        settings.get::<panel::PanelSettings>().write_timeout_secs >= 1,
        "panel.writeTimeoutSecs must be at least 1, got 0"
    );
    ensure!(
        settings.get::<panel::PanelSettings>().head_limit_bytes >= 1,
        "panel.headLimitBytes must be at least 1, got 0"
    );
    Ok(())
}

/// Overlays `overlay` onto `base`, table by table, and records `origin` as the source of every
/// leaf it sets under its dotted key.
fn merge_into(
    base: &mut toml::Table,
    overlay: toml::Table,
    origin: &Origin,
    prefix: &str,
    sources: &mut BTreeMap<String, Origin>,
) {
    for (key, value) in overlay {
        let dotted = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            toml::Value::Table(table) => {
                if !table.is_empty() {
                    sources.insert(dotted.clone(), origin.clone());
                }
                let slot = base
                    .entry(key)
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                if !slot.is_table() {
                    *slot = toml::Value::Table(toml::Table::new());
                }
                if let toml::Value::Table(slot) = slot {
                    merge_into(slot, table, origin, &dotted, sources);
                }
            }
            value => {
                base.insert(key, value);
                sources.insert(dotted, origin.clone());
            }
        }
    }
}

/// A profile's `tools.deny` adds to the layers' list instead of replacing it: a deny list is a safety
/// list, so no profile re-allows a tool the user or a project denied. The layered entries come first,
/// each name listed once. Every other array a profile sets still replaces the layered one.
fn union_tools_deny(layered: &toml::Table, patch: &mut toml::Table) {
    let Some(toml::Value::Table(tools)) = patch.get_mut("tools") else {
        return;
    };
    let Some(toml::Value::Array(added)) = tools.get_mut("deny") else {
        return;
    };
    let layered_deny = layered
        .get("tools")
        .and_then(toml::Value::as_table)
        .and_then(|table| table.get("deny"))
        .and_then(toml::Value::as_array);
    let mut union: Vec<toml::Value> = Vec::new();
    for value in layered_deny.into_iter().flatten().chain(added.iter()) {
        if !union.contains(value) {
            union.push(value.clone());
        }
    }
    *added = union;
}

/// Rejects a count-valued key whose value is negative or not finite, before serde runs. serde's
/// error does not name the key, so the file and key are named here.
fn check_counts(path: &Path, layer: &toml::Table) -> Result<()> {
    for meta in registry() {
        let (Some(value), true) = (
            dotted(layer, meta.id),
            matches!(meta.ty, SettingTy::Int | SettingTy::Float),
        ) else {
            continue;
        };
        if matches!(
            meta.id,
            "compaction.thresholdPercent"
                | "compaction.thresholdTokens"
                | "compaction.laneThresholdTokens"
        ) && value.as_integer() == Some(-1)
        {
            continue;
        }
        if meta.id == "gate.scratchStatusRows" {
            ensure!(
                value.as_integer().is_some_and(|n| n >= 1),
                "{} in {}: {value} must be a whole number of at least 1",
                meta.id,
                path.display()
            );
            continue;
        }
        let count = match value {
            toml::Value::Integer(n) => *n >= 0,
            toml::Value::Float(f) => f.is_finite() && *f >= 0.0,
            _ => continue,
        };
        ensure!(
            count,
            "{} in {}: {value} must be a finite, non-negative number",
            meta.id,
            path.display()
        );
    }
    Ok(())
}

/// Rejects an enum-valued key that names no variant, before serde runs. serde's error does not name
/// the key, and the key is what the user must fix, so the file and key are named here.
fn check_enum_values(path: &Path, layer: &toml::Table) -> Result<()> {
    for meta in registry() {
        let SettingTy::Enum(variants) = meta.ty else {
            continue;
        };
        let Some(value) = dotted(layer, meta.id) else {
            continue;
        };
        let known = value.as_str().is_some_and(|text| variants.contains(&text));
        ensure!(
            known,
            "{} in {}: {value} is not one of {}",
            meta.id,
            path.display(),
            variants.join(", ")
        );
    }
    Ok(())
}

/// Rejects an `enabledModels` pattern that is not a valid glob, before the layer merges, and names
/// the file and the pattern. `offered` compiles the same patterns with the same flags.
fn check_patterns(path: &Path, layer: &toml::Table) -> Result<()> {
    let Some(toml::Value::Array(patterns)) = dotted(layer, "enabledModels") else {
        return Ok(());
    };
    for pattern in patterns.iter().filter_map(toml::Value::as_str) {
        let built = GlobBuilder::new(pattern)
            .case_insensitive(true)
            .literal_separator(true)
            .build();
        if let Err(error) = built {
            bail!(
                "enabledModels in {}: '{pattern}' is not a valid glob: {error}",
                path.display()
            );
        }
    }
    Ok(())
}

/// The value at the dotted `id` in `table`, or `None` when no such key is set.
fn dotted<'a>(table: &'a toml::Table, id: &str) -> Option<&'a toml::Value> {
    match id.split_once('.') {
        None => table.get(id),
        Some((head, rest)) => match table.get(head)? {
            toml::Value::Table(child) => dotted(child, rest),
            _ => None,
        },
    }
}

/// A settings group read as one typed value. The store holds each group by its type, and
/// `Settings::get` hands the group back parsed at load, so a caller reads its table without naming a field.
pub trait Group: Clone + PartialEq + std::fmt::Debug + Send + Sync + 'static {
    /// The document the group's rows live in. `Settings` for settings groups.
    type Doc;
    /// The dotted settings table the group is read from, e.g. `update`.
    const KEY: &'static str;
    /// Every settings key the group owns.
    const ROWS: &'static [SettingMeta];
    /// The group's built-in values as TOML body text, with no `[table]` header. The group owns its
    /// defaults; [`defaults`] lays them under [`Group::KEY`].
    const DEFAULTS: &'static str;
}

/// Every group a loaded `Settings` holds, one value per group type.
#[derive(Debug, Default)]
pub struct Groups(std::collections::BTreeMap<TypeId, Box<dyn Held>>);

/// A group as the store keeps it, type-erased so every group can sit in one map.
trait Held: std::fmt::Debug + Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
    fn clone_held(&self) -> Box<dyn Held>;
    fn eq_held(&self, other: &dyn Held) -> bool;
}

impl<G: Group> Held for G {
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn clone_held(&self) -> Box<dyn Held> {
        Box::new(self.clone())
    }
    fn eq_held(&self, other: &dyn Held) -> bool {
        other
            .as_any()
            .downcast_ref::<G>()
            .is_some_and(|other| self == other)
    }
}

impl Groups {
    fn put<G: Group>(&mut self, group: G) {
        self.0.insert(TypeId::of::<G>(), Box::new(group));
    }

    fn get<G: Group<Doc = Settings>>(&self) -> &G {
        self.0
            .get(&TypeId::of::<G>())
            .and_then(|held| held.as_any().downcast_ref())
            .expect("every settings group is loaded")
    }

    fn get_mut<G: Group<Doc = Settings>>(&mut self) -> &mut G {
        self.0
            .get_mut(&TypeId::of::<G>())
            .and_then(|held| held.as_any_mut().downcast_mut())
            .expect("every settings group is loaded")
    }
}

impl Clone for Groups {
    fn clone(&self) -> Self {
        Self(
            self.0
                .iter()
                .map(|(id, held)| (*id, held.clone_held()))
                .collect(),
        )
    }
}

impl PartialEq for Groups {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .all(|(id, held)| other.0.get(id).is_some_and(|o| held.eq_held(o.as_ref())))
    }
}

const CORE_0: &[SettingMeta] = &[
    SettingMeta {
        id: "advisor.enabled",
        category: Category::Models,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Run a read-only advisor review after each completed turn when `modelRoles.advisor` resolves. `--advisor` enables it for one run.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "defaultModel",
        category: Category::Models,
        ty: SettingTy::Str,
        default: "unset",
        doc: "Startup model id, or `provider/id` to name the row exactly. The runtime reads it from the merged layers. `--model` wins over it, and `defaultModel` in `assets/config/app.toml` is the fallback.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "defaultProvider",
        category: Category::Models,
        ty: SettingTy::Str,
        default: "unset",
        doc: "Provider a bare `--model` id and a bare `defaultModel` resolve under, as `provider/id`. `--provider` wins over it for one run. Unset means a bare id is looked up as given.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "chain",
        category: Category::Models,
        ty: SettingTy::Str,
        default: "unset",
        doc: "Name of a `[chains.<name>]` route in `<agent_dir>/accounts.toml`. A `--model` given for the run wins over the chain. Otherwise the chain's first step is the model the run starts on, and a failed call moves to the next step once the retries are spent, or after `accounts.fallbackAfter` 5xx, transport or timeout failures in a row; a reply that shows no first token within `firstTokenTimeoutMs` moves to the next step at once, with no retry on the same model. Unset: the run's model alone. Global layer only.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "authDir",
        category: Category::Keys,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Directory of cli-proxy login files Frank reads as account sources: one account per `*.json` file at any depth, read-only. Each file's `type` names its provider, and its `label` or `email` names the account. Unset: no accounts come from a directory. Global layer only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

const CORE_1: &[SettingMeta] = &[
    SettingMeta {
        id: "defaultProjectTrust",
        category: Category::Safety,
        ty: SettingTy::Enum(&["ask", "always", "never"]),
        default: "ask",
        doc: "Trust for a project with no stored decision. Global layer only: a project file cannot raise its own trust. See Project trust.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "offline",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Skip startup network operations: MCP servers do not connect. `--offline` wins.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "defaultThinkingLevel",
        category: Category::Models,
        ty: SettingTy::Enum(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        default: "medium",
        doc: "Startup thinking level. A reasoning row's request sends it and the chat footer shows it.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "activeProfile",
        category: Category::Profiles,
        ty: SettingTy::Str,
        default: "default",
        doc: "The profile a launch starts from: `profiles/<name>/` under the agent directory, which adds its own model rows, instructions, playbooks and skills on top of the always-loaded `base/`. `--profile <name>` and `FRANK_PROFILE` pick another for one run over this key, and `/profile <name>` switches the running session without writing it; `/profile <name> --save` writes it. A name with no folder falls back to `default` with one diagnostic.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "printProfile",
        category: Category::Profiles,
        ty: SettingTy::Str,
        default: "print",
        doc: "The profile a text print run takes (`frank -p`, a bare message) when neither `--profile` nor `FRANK_PROFILE` names one: `profiles/<name>/` under the agent directory or the seed. The default `print` profile sets `tools.deny` to `task` and `prompt.skills` to false, so the first request is smaller. An empty value keeps `activeProfile` for print runs, as before. A print run that continues or names an existing session (`-c`, `--session`, `--fork`, `--session-id`) keeps that session's own profile. A profile's `tools.deny` adds to the layered deny list rather than replacing it. The chat screen ignores this key; a print run that hands its turn to a running daemon opens that session on this profile.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "theme",
        category: Category::Appearance,
        ty: SettingTy::Themes,
        default: AUTO_THEME,
        doc: "The named chat theme whose look applies: a built-in from `assets/themes/`, or a file in the agent directory's `themes/`. Changing it in `/settings` repaints the chat at once and writes the global file, and so does editing the settings files or the theme file by hand: the open chat re-reads them at its next look poll, within about one `chat.lookPollMs` (2000 ms by default), and repaints with no restart, and a running turn and its children are untouched. `auto` asks the terminal for its background at startup and draws `chat.lightTheme` or `chat.darkTheme`.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "rolesDir",
        category: Category::Profiles,
        ty: SettingTy::Str,
        default: "roles",
        doc: "Directory name a role folder tree lives under, in the agent directory and in a trusted project's config directory. Each folder is `roles/<role>/{agent.md,role.toml,tools.toml,skills.toml,extensions.toml}`, plus `brief.md` and `orders/` for a role that carries a launch template ([subagents.md](subagents.md)).",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "enabledModels",
        category: Category::Models,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Glob patterns for the models `/model` offers. A pattern matches a row's `provider/id` or its bare `id`, ignoring ASCII case, and `*` does not cross a `/`. Empty means every row is offered. An explicit `/model provider/id` and `--model` are not limited by it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "disabledProviders",
        category: Category::Models,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Provider ids switched off, set with `frank provider off <id>` and `frank provider on <id>`. A row or chain step on a listed provider is never routed to, and a run whose every step is off stops with the command that turns one back on. Global only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "enabledProviders",
        category: Category::Models,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Shipped provider ids switched on, set with `frank provider on <id>` and `frank provider off <id>`. Every shipped provider is off unless it is listed here and not in `disabledProviders`. A shipped provider stays on, while no settings layer or profile sets this key, when an account row names it, its catalog credential env var is set and non-empty or its own-login model row's credentialCommand resolves to a usable credential; once it is set, even to `[]`, the list alone decides. Global only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "enabledAgents",
        category: Category::Profiles,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Agent types switched on by name, `*` for all. A type whose agent.md header says `offer: on-request` or `offer: factory` is off until it is listed; `frank role on <name>` adds it. Your own types are always on. Global only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

const CORE_2: &[SettingMeta] = &[
    SettingMeta {
        id: "modelRoles",
        category: Category::Models,
        ty: SettingTy::Table("str"),
        default: "{}",
        doc: "Model rows for seats. A seat's `model` entry `@x` takes this table's `x` value, and a role with no row is skipped. A row value is a catalog id or `provider/id`, resolved like `defaultModel`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "modelSets",
        category: Category::Models,
        ty: SettingTy::Table("set"),
        default: "{}",
        doc: "Named model sets `frank role use <name>` applies. Each `[modelSets.<name>]` table maps a role to a model, a catalog id or `provider/id`, as `modelRoles` does. A set whose model has no catalog row, or whose role has no role folder, fails settings load and names the set. `frank role use` writes the set's rows into `modelRoles` in one write and leaves the roles the set does not name as they are.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "thinkingLevels",
        category: Category::Models,
        ty: SettingTy::Table("str"),
        default: "{}",
        doc: "Per-model thinking levels, key `provider/id` (or a bare catalog id), value a `ThinkingLevel` name; the chat's model picker writes it and a later pick of that model restores it. Default `{}`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "thinkingLevelsByRole",
        category: Category::Models,
        ty: SettingTy::Table("str"),
        default: "{}",
        doc: "The startup thinking level per seat role; the thinking picker's save-as-default writes it, the chat startup and child spawns read it, `frank role show` reports it. Key role name, value a `ThinkingLevel` name. Default `{}`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "aliases",
        category: Category::Models,
        ty: SettingTy::Table("list"),
        default: "{}",
        doc: "Named flag lists `--alias <name>` expands, keyed by name. Each value is a list of flag strings, as `quick = [\"--model\", \"gpt-5\"]`. Read from the agent directory's `settings.toml` only, so an alias means the same thing in every directory.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "sessionDir",
        category: Category::Sessions,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Directory for saved sessions. Sessions are M1.5.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "cacheRetention",
        category: Category::Models,
        ty: SettingTy::Enum(&["none", "short", "long"]),
        default: "unset",
        doc: "Length of the prompt-cache marker on `anthropic-messages` rows. `none` writes no marker. `long` asks for a one-hour window, and only on a row whose `supportsLongCacheRetention` is true; any other row gets the short marker. `unset` leaves it to the row: its own `cacheRetention`, else one hour on a Claude subscription login and five minutes on an API key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "thinkingProgressUpdates",
        category: Category::Models,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Ask the Claude models that write progress updates for them, so stream rules also check the note written before a tool call. Costs the reasoning summaries: the chat then shows the notes only. Rules see a summary of the note, not its exact words.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "cacheMessageWindow",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "2",
        doc: "How many of the most recent user messages get a cache marker on `anthropic-messages` rows, capped by the four-breakpoint limit: with a system prompt and tools, at most two; with a `systemIdentity` row, at most one. `openai-completions` rows ignore it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "httpIdleTimeoutMs",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "300000",
        doc: "Idle budget in milliseconds for a provider reply. It bounds two waits: the wait for the response headers, and each gap with no body bytes. A request that gets no headers in time fails with a timeout that is retried; a body gap fails with an error that names the model. `0` disables both deadlines.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "httpIdlePingMaxMultiplier",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "3",
        doc: "On `anthropic-messages` rows, how long `ping` events keep an otherwise quiet reply open: a ping restarts the `httpIdleTimeoutMs` window only after a real stream event, and only within this many idle budgets of the last one. `0` means a ping never restarts it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "firstTokenTimeoutMs",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "0",
        doc: "Milliseconds a provider request may take to show its first token (any content block after the reply starts) before it is aborted. The attempt is recorded in the usage ledger, the holder cools for `accounts.transientCooldownMs` after cause `first_token_timeout`, and the route falls to the next step of its chain at once, with no retry on the same model. A reply that has shown a token is never cut by this deadline. `0` disables it. Independent of `httpIdleTimeoutMs`, which bounds each later gap.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "httpStreamEventMaxBytes",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "16777216",
        doc: "Largest single provider stream event in bytes: one SSE `data:` line, or the data lines of one event joined. An event over the cap fails the reply with an error that names this key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "shellPath",
        category: Category::Tools,
        ty: SettingTy::Path,
        default: "unset",
        doc: "Shell executable for the bash tool. Overrides `[bash] shell` for the run; an empty value leaves the configured shell alone. A set path must exist.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "defaultTools",
        category: Category::Tools,
        ty: SettingTy::List("str"),
        default: r#"["read", "grep", "find", "ls", "edit", "write", "bash", "todo", "task", "wait", "jobs", "ask", "webfetch"]"#,
        doc: "Tools enabled at startup. The runtime builds exactly this list; `web_search` on the list is dropped unless `webSearch.model` is set. Pi's `+name` and `-name` forms are not parsed. An unknown name is left out, and the run reports `unknown tool in defaultTools: <name>` once on stderr.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "skills",
        category: Category::Skills,
        ty: SettingTy::List("path"),
        default: "[]",
        doc: "Extra skill paths, loaded before the default skill folders so they win a name clash. Each entry resolves against the directory of the settings file that sets it, and `~` expands. An entry is a directory of skills or one `.md` file. A project list replaces the global list.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "skillDescriptionChars",
        category: Category::Skills,
        ty: SettingTy::Int,
        default: "100",
        doc: "Longest description the system prompt prints for one skill, in characters. A longer description is cut at a sentence end when one falls late enough, else at a word end, and ends in an ellipsis. The index prints one line per skill, `<name>: <description>`, and the skill's file is read by name. `0` prints each description whole.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "prompts",
        category: Category::Skills,
        ty: SettingTy::List("path"),
        default: "[]",
        doc: "Extra prompt-template paths, loaded before the default template folders so they win a name clash. Each entry resolves against the directory of the settings file that sets it, and `~` expands. An entry is a directory of templates or one `.md` file. A project list replaces the global list.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "promptDocs",
        category: Category::Skills,
        ty: SettingTy::List("str"),
        default: r#"["README.md", "docs/index.md", "docs/how-frank-works.md"]"#,
        doc: "Whether the system prompt carries its docs addressing block. This list only gates the block's presence: non-empty keeps it, an empty list (`[]`) drops it. The pages are embedded in the binary and never pasted into the prompt; read one with `docs://<path>`, and bare `docs://` names every page. Every page the binary carries stays readable with `docs://<path>` whether or not this list names it. A name no page answers to prints a warning and is skipped.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "defaultExtensionTools",
        category: Category::Extensions,
        ty: SettingTy::List("str"),
        default: r#"["*"]"#,
        doc: "Extension tool names the main agent gets. `eval` is the kernel tool offered when a kernel started, and `*` offers every extension tool the registry offers. Any other name must be one an extension's `frank.tools` provides; a name no extension provides prints a warning and the run goes on without it. A task child gets extension tools only through its seat's `extensionTools`, never from this list.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "defaultExtensionHooks",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the main agent's tool calls raise hooks (PreToolUse, PostToolUse and Stop): the file hooks under the agent dir's `hooks/`, under `hookRoots` and in plugins, and the extensions' hooks. When `false` no hook command is discovered, so none starts at a turn end. Default `true`: a guard a child agent can step around guards nothing, so the hooks must reach every agent unless a user turns them off.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "defaultExtensionHostTools",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether an extension serving the main agent may send `frank/tools/call`. Default `true`, for the same reason as `defaultExtensionHooks`: a call is checked against the calling agent's own offered tools, so the check is what limits it.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "contextMaxBytes",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "65536",
        doc: "Byte budget for the workspace instruction block (`AGENTS.md` and the other `contextFileNames`) in the system prompt. Over budget the least specific file is dropped first, then the most specific one is cut at a character boundary, and the block ends with a line naming what was cut. `0` removes the cap.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "contextImportMaxDepth",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "5",
        doc: "Maximum recursive context file import hops. `0` disables imports.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "toolResultContextPermille",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "100",
        doc: "Share of the model's context window one tool result may take, in parts per thousand, converted to bytes at `compaction.charsPerToken` and capped at `[tools] maxBytes` in app.toml. A row with no `contextWindow`, or `0` here, keeps `[tools] maxBytes`. See [tools.md](tools.md#output-truncation).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "steeringMode",
        category: Category::Chat,
        ty: SettingTy::Enum(&["all", "one-at-a-time"]),
        default: "one-at-a-time",
        doc: "How queued steering messages reach a running reply. `one-at-a-time` delivers the oldest queued message at each model call. `all` delivers every queued message at once.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "skillInvocation",
        category: Category::Skills,
        ty: SettingTy::Enum(&["reference", "inline"]),
        default: "reference",
        doc: "What `/skill:<name>` sends in place of the skill. `reference` sends its name, path and description, and the model reads the file with `read skill://<name>`; `inline` sends the whole SKILL.md body in the message.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "followUpMode",
        category: Category::Chat,
        ty: SettingTy::Enum(&["all", "one-at-a-time"]),
        default: "one-at-a-time",
        doc: "How queued follow-up messages start the next run. `one-at-a-time` starts a run on the oldest queued follow-up. `all` starts one run with every queued follow-up.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

const CORE_4: &[SettingMeta] = &[
    SettingMeta {
        id: "reloadBinary",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Chat only. When the installed `frank` file changes and the chat is idle, the chat restarts into the new build as `/restart` does, carrying the draft, the scroll position when the view is scrolled away from the end, and the queued messages. A build from the same commit is accepted without a restart. Default off. With it on, the daemon's own reload also takes a ready newer build at once, without `daemon.reloadMinIntervalSecs`; with it off, that interval applies. The daemon's own-binary self-reload watch runs whatever this key says.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "reloadBinaryPollSeconds",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "2",
        doc: "Seconds between checks of the installed `frank` file while `reloadBinary` is on. A value of 0 counts as 1. A negative value fails the settings load. The daemon's own-binary self-reload watch polls on the same interval and always runs.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "shellCommandTimeoutMs",
        category: Category::Keys,
        ty: SettingTy::Int,
        default: "10000",
        doc: "Milliseconds a settings value's `!command` may run before it resolves to the empty string; the limit also bounds draining stdout after the shell itself has exited, so a detached grandchild keeping the pipe open cannot stretch the load past it. At the deadline the read end is closed and the value resolves to the empty string with a warning. A value of 0 fails the settings load. A project layer's `!command` never runs, whatever this is set to.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
];

static REGISTRY: LazyLock<Vec<SettingMeta>> = LazyLock::new(|| {
    let mut rows = Vec::new();
    rows.extend_from_slice(CORE_0);
    rows.extend_from_slice(providers::ROWS);
    rows.extend_from_slice(providers::LANE_ROWS);
    rows.extend_from_slice(CORE_1);
    rows.extend_from_slice(CORE_2);
    rows.extend_from_slice(actions::ROWS);
    rows.extend_from_slice(playbook_roles::PLAYBOOKS_ROWS);
    rows.extend_from_slice(chat::ROWS);
    rows.extend_from_slice(chat_design::ROWS);
    rows.extend_from_slice(tui::ROWS);
    rows.extend_from_slice(plan::ROWS);
    rows.extend_from_slice(prewalk::ROWS);
    rows.extend_from_slice(prompt::ROWS);
    rows.extend_from_slice(goal::ROWS);
    rows.extend_from_slice(handoff::ROWS);
    rows.extend_from_slice(context_promotion::ROWS);
    rows.extend_from_slice(session::ROWS);
    rows.extend_from_slice(task::ROWS);
    rows.extend_from_slice(priority::ROWS);
    rows.extend_from_slice(experiments::ROWS);
    rows.extend_from_slice(task_serial::ROWS);
    rows.extend_from_slice(review::ROWS);
    rows.extend_from_slice(tools::ROWS);
    rows.extend_from_slice(bash::ROWS);
    rows.extend_from_slice(bash_limits::ROWS);
    rows.extend_from_slice(sandbox::ROWS);
    rows.extend_from_slice(web::ROWS);
    rows.extend_from_slice(media::ROWS);
    rows.extend_from_slice(lsp::ROWS);
    rows.extend_from_slice(memory::ROWS);
    rows.extend_from_slice(addr::ROWS);
    rows.extend_from_slice(magic::ROWS);
    rows.extend_from_slice(curation::ROWS);
    rows.extend_from_slice(eval::ROWS);
    rows.extend_from_slice(ast::ROWS);
    rows.extend_from_slice(tool_tuning::ROWS);
    rows.extend_from_slice(tool_tuning::BTW_ROWS);
    rows.extend_from_slice(browser::ROWS);
    rows.extend_from_slice(computer::ROWS);
    rows.extend_from_slice(metrics::ROWS);
    rows.extend_from_slice(sessions::ROWS);
    rows.extend_from_slice(spend::ROWS);
    rows.extend_from_slice(rpc::ROWS);
    rows.extend_from_slice(session_search::ROWS);
    rows.extend_from_slice(program::ROWS);
    rows.extend_from_slice(orchestrate::ROWS);
    rows.extend_from_slice(ledger::ROWS);
    rows.extend_from_slice(session_picker::ROWS);
    rows.extend_from_slice(panel::ROWS);
    rows.extend_from_slice(panel::LOGIN_ROWS);
    rows.extend_from_slice(secrets::ROWS);
    rows.extend_from_slice(fx::ROWS);
    rows.extend_from_slice(fx_startup::ROWS);
    rows.extend_from_slice(gate::ROWS);
    rows.extend_from_slice(silent::ROWS);
    rows.extend_from_slice(proxy::ROWS);
    rows.extend_from_slice(relay::ROWS);
    rows.extend_from_slice(CORE_4);
    rows.extend_from_slice(build::ROWS);
    rows.extend_from_slice(capacity::ROWS);
    rows.extend_from_slice(pretty::ROWS);
    rows.extend_from_slice(tripwire::ROWS);
    rows.extend_from_slice(feature_trial::ROWS);
    rows.extend_from_slice(daemon::ROWS);
    rows.extend_from_slice(bench::ROWS);
    rows.extend_from_slice(inbox::ROWS);
    rows.extend_from_slice(factory::ROWS);
    rows.extend_from_slice(lanes::ROWS);
    rows.extend_from_slice(lane_mail::ROWS);
    rows.extend_from_slice(playbook_roles::ROWS);
    rows.extend_from_slice(replay::ROWS);
    rows.extend_from_slice(devices::ROWS);
    rows.extend_from_slice(repos::ROWS);
    rows.extend_from_slice(remote::MACHINES_ROWS);
    rows.extend_from_slice(remote::REMOTE_ROWS);
    rows.extend_from_slice(land::ROWS);
    rows.extend_from_slice(update::ROWS);
    rows.extend_from_slice(init::ROWS);
    rows.extend_from_slice(safety::ROWS);
    rows.extend_from_slice(templates::ROWS);
    rows.extend_from_slice(isolation::ROWS);
    rows.extend_from_slice(msg::ROWS);
    rows.extend_from_slice(chan::ROWS);
    rows.extend_from_slice(acp::ROWS);
    rows.extend_from_slice(mcp::ROWS);
    rows.extend_from_slice(hooks::ROWS);
    rows.extend_from_slice(balance::ROWS);
    rows.extend_from_slice(todo::ROWS);
    rows.extend_from_slice(judge::ROWS);
    rows.extend_from_slice(decision::ROWS);
    rows.extend_from_slice(backup::ROWS);
    rows.extend_from_slice(kb::ROWS);
    rows.extend_from_slice(research::ROWS);
    rows
});

/// Every settings key, in registry order. Each entry's `category` names its area: `frank config show`
/// prints the keys grouped by category under the `# <label>` headings (`listing::sections`), and
/// `docs/settings.md` has one `###` block per category. Neither prints in this order.
pub fn registry() -> &'static [SettingMeta] {
    REGISTRY.as_slice()
}

/// The ids of the settings keys removed with no replacement. A settings file still holding one is refused at load.
pub fn removed_key_ids() -> impl Iterator<Item = &'static str> {
    REMOVED_KEYS.iter().map(|(id, _, _)| *id)
}

/// The ids of the settings keys whose scope is `Agent`, in registry order: the keys `frank host update` sends.
pub fn agent_keys() -> impl Iterator<Item = &'static str> {
    registry()
        .iter()
        .filter(|meta| meta.scope == Scope::Agent)
        .map(|meta| meta.id)
}

/// The registry entry for the dotted `id`, or `None` when no settings key has that name.
pub fn lookup(id: &str) -> Option<&'static SettingMeta> {
    registry().iter().find(|meta| meta.id == id)
}

/// The value of settings key `id`, rendered as text. `defaultModel` falls back to the app
/// config's value when no settings layer sets it, matching `runtime::default_model`.
pub fn value_of(settings: &Settings, app: &AppDoc, id: &str) -> Result<String> {
    if let Some(value) = init::value(settings, id)
        .or_else(|| chat::value(settings, id))
        .or_else(|| fx::value(settings, id))
        .or_else(|| curation::value(settings, id))
        .or_else(|| decision::value(settings, id))
        .or_else(|| priority::value(settings, id))
        .or_else(|| experiments::value(settings, id))
        .or_else(|| eval::value(settings, id))
        .or_else(|| judge::value(settings, id))
        .or_else(|| mcp::value(settings, id))
        .or_else(|| providers::value(settings, id))
        .or_else(|| providers::lane_value(settings, id))
        .or_else(|| tool_tuning::value(settings, id))
        .or_else(|| handoff::value(settings, id))
        .or_else(|| magic::value(settings, id))
        .or_else(|| pretty::value(settings, id))
        .or_else(|| prewalk::value(settings, id))
        .or_else(|| prompt::value(settings, id))
        .or_else(|| session::value(settings, id))
        .or_else(|| session_picker::value(settings, id))
        .or_else(|| silent::value(settings, id))
        .or_else(|| templates::value(settings, id))
        .or_else(|| todo::value(settings, id))
        .or_else(|| tui::value(settings, id))
        .or_else(|| bash::value(settings, id))
        .or_else(|| bash_limits::value(settings, id))
        .or_else(|| task_serial::value(settings, id))
        .or_else(|| browser::value(settings, id))
        .or_else(|| computer::value(settings, id))
        .or_else(|| devices::value(settings, id))
        .or_else(|| lsp::value(settings, id))
        .or_else(|| balance::value(settings, id))
        .or_else(|| media::value(settings, id))
        .or_else(|| web::value(settings, id))
        .or_else(|| land::value(settings, id))
        .or_else(|| repos::value(settings, id))
        .or_else(|| capacity::value(settings, id))
        .or_else(|| review::value(settings, id))
        .or_else(|| msg::value(settings, id))
        .or_else(|| inbox::value(settings, id))
        .or_else(|| factory::value(settings, id))
        .or_else(|| build::value(settings, id))
        .or_else(|| lanes_value::value(settings, id))
        .or_else(|| lane_mail::value(settings, id))
        .or_else(|| playbook_roles::value(settings, id))
        .or_else(|| acp::value(settings, id))
        .or_else(|| addr::value(settings, id))
        .or_else(|| ast::value(settings, id))
        .or_else(|| backup::value(settings, id))
        .or_else(|| context_promotion::value(settings, id))
        .or_else(|| daemon::value(settings, id))
        .or_else(|| bench::value(settings, id))
        .or_else(|| goal::value(settings, id))
        .or_else(|| hooks::value(settings, id))
        .or_else(|| kb::value(settings, id))
        .or_else(|| research::value(settings, id))
        .or_else(|| plan::value(settings, id))
        .or_else(|| program::value(settings, id))
        .or_else(|| orchestrate::value(settings, id))
        .or_else(|| ledger::value(settings, id))
        .or_else(|| replay::value(settings, id))
        .or_else(|| spend::value(settings, id))
        .or_else(|| rpc::value(settings, id))
        .or_else(|| update::value(settings, id))
        .or_else(|| gate::value(settings, id))
        .or_else(|| isolation::value(settings, id))
        .or_else(|| memory::value(settings, id))
        .or_else(|| metrics::value(settings, id))
        .or_else(|| sessions::value(settings, id))
        .or_else(|| proxy::value(settings, id))
        .or_else(|| relay::value(settings, id))
        .or_else(|| safety::value(settings, id))
        .or_else(|| session_search::value(settings, id))
        .or_else(|| tripwire::value(settings, id))
        .or_else(|| feature_trial::value(settings, id))
        .or_else(|| panel::value(settings, id))
        .or_else(|| secrets::value(settings, id))
        .or_else(|| sandbox::value(settings, id))
        .or_else(|| chan::value(settings, id))
        .or_else(|| tools::value(settings, id))
        .or_else(|| remote::value(settings, id))
        .or_else(|| task::value(settings, id))
        .or_else(|| actions::value(settings, id))
    {
        return Ok(value);
    }
    Ok(match id {
        "advisor.enabled" => settings.advisor.enabled.to_string(),
        "defaultModel" => settings
            .default_model
            .clone()
            .unwrap_or_else(|| app.default_model.clone()),
        "defaultProvider" => text_or_unset(&settings.default_provider),
        "chain" => text_or_unset(&settings.chain),
        "defaultProjectTrust" => trust_name(settings.default_project_trust).to_owned(),
        "defaultThinkingLevel" => settings.default_thinking_level.name().to_owned(),
        "activeProfile" => settings.active_profile.clone(),
        "printProfile" => settings.print_profile.clone(),
        "theme" => settings.theme.clone(),
        "rolesDir" => settings.roles_dir.clone(),
        "enabledModels" => {
            if settings.enabled_models.is_empty() {
                "[]".to_owned()
            } else {
                settings.enabled_models.join(",")
            }
        }
        "disabledProviders" => {
            if settings.disabled_providers.is_empty() {
                "[]".to_owned()
            } else {
                settings.disabled_providers.join(",")
            }
        }
        "enabledProviders" => {
            if settings.enabled_providers.is_empty() {
                "[]".to_owned()
            } else {
                settings.enabled_providers.join(",")
            }
        }
        "enabledAgents" => {
            if settings.enabled_agents.is_empty() {
                "[]".to_owned()
            } else {
                settings.enabled_agents.join(",")
            }
        }
        "sessionDir" => text_or_unset(&settings.session_dir),
        "cacheRetention" => settings.cache_retention.map_or_else(
            || "unset".to_owned(),
            |retention| retention_name(retention).to_owned(),
        ),
        "cacheMessageWindow" => settings.cache_message_window.to_string(),
        "thinkingProgressUpdates" => settings.thinking_progress_updates.to_string(),
        "httpIdleTimeoutMs" => settings.http_idle_timeout_ms.to_string(),
        "httpIdlePingMaxMultiplier" => settings.http_idle_ping_max_multiplier.to_string(),
        "firstTokenTimeoutMs" => settings.first_token_timeout_ms.to_string(),
        "httpStreamEventMaxBytes" => settings.http_stream_event_max_bytes.to_string(),
        "shellPath" => text_or_unset(&settings.shell_path),
        "authDir" => text_or_unset(&settings.auth_dir),
        "defaultTools" => settings.default_tools.join(","),
        "defaultExtensionTools" => settings.default_extension_tools.join(","),
        "defaultExtensionHooks" => settings.default_extension_hooks.to_string(),
        "defaultExtensionHostTools" => settings.default_extension_host_tools.to_string(),
        "skills" => settings.skills.join(","),
        "skillDescriptionChars" => settings.skill_description_chars.to_string(),
        "skillInvocation" => skill_invocation_name(settings.skill_invocation).to_owned(),
        "prompts" => settings.prompts.join(","),
        "playbooks" => settings.playbooks.join(","),
        "promptDocs" => settings.prompt_docs.join(","),
        "contextMaxBytes" => settings.context_max_bytes.to_string(),
        "contextImportMaxDepth" => settings.context_import_max_depth.to_string(),
        "toolResultContextPermille" => settings.tool_result_context_permille.to_string(),
        "steeringMode" => queue_mode_name(settings.steering_mode).to_owned(),
        "followUpMode" => queue_mode_name(settings.follow_up_mode).to_owned(),
        "reloadBinary" => settings.reload_binary.to_string(),
        "reloadBinaryPollSeconds" => settings.reload_binary_poll_seconds.to_string(),
        "shellCommandTimeoutMs" => settings.shell_command_timeout_ms.to_string(),
        "modelSets" => {
            if settings.model_sets.is_empty() {
                "{}".to_owned()
            } else {
                settings
                    .model_sets
                    .iter()
                    .map(|(name, set)| {
                        let inner = set
                            .iter()
                            .map(|(role, model)| format!("{role}={model}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("{name}: {inner}")
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            }
        }
        "modelRoles" => {
            if settings.model_roles.is_empty() {
                "{}".to_owned()
            } else {
                settings
                    .model_roles
                    .iter()
                    .map(|(role, model)| format!("{role}={model}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "thinkingLevels" => {
            if settings.thinking_levels.is_empty() {
                "{}".to_owned()
            } else {
                settings
                    .thinking_levels
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "thinkingLevelsByRole" => {
            if settings.thinking_levels_by_role.is_empty() {
                "{}".to_owned()
            } else {
                settings
                    .thinking_levels_by_role
                    .iter()
                    .map(|(role, level)| format!("{role}={level}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "aliases" => {
            if settings.aliases.is_empty() {
                "{}".to_owned()
            } else {
                settings
                    .aliases
                    .iter()
                    .map(|(name, args)| format!("{name}={}", args.join(" ")))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        "offline" => settings.offline.to_string(),
        other => bail!("settings key {other} has no value reader"),
    })
}
