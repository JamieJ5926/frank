//! The tool table: every tool a run can offer, in table order. A base tool (`frank-tools`) is built
//! from `frank_tools::env::Config` and `Services`, which this file builds from the run's settings and
//! its `RunServices`. A pack tool (lanes, web, memory, lsp) is built from `RunConfig` and
//! `RunServices` directly. The name list, the read-only set, the alias and the lookup all derive
//! from the one table.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use anyhow::{Result, bail};
use frank_ai::stream::StreamOptions;
use frank_ast::ast::language::LanguageTable;
use frank_machine::host::HostPlan;
use frank_machine::host::bash_config::BashConfig;
use frank_settings::Settings;
use frank_settings::addr::AddrSettings;
use frank_settings::ast::AstSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::lsp::LspSettings;
use frank_settings::media::MediaSettings;
use frank_settings::memory::MemorySettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::tool_tuning::{FindToolSettings, ReadToolSettings, ToolTuning};
use frank_settings::tools::ToolsSettings;
use frank_settings::web::{WebSearchSettings, WebfetchSettings};
use frank_tool_api::api::{ToolDefinition, ToolEnv, ToolHost};
use frank_tool_api::dispatch::{Catalog, GatedTool};
use frank_tool_api::doc_lookup::DocLookup;
use frank_tool_api::lane_watcher::LaneWatcher;
use frank_tool_api::path_refusal::PathRefusal;
use frank_tool_api::spill::SpillConfig;
use frank_tool_media::media::{Kind, MediaTool};
use frank_tool_trait::types::BoxFuture;
use frank_tools::device;
use frank_tools::env::{Config, Entry, MailWatcher, QueryJudge, Services};
use frank_tools::write::ToolAllowlist;
use frank_tools_lanes::host::LaneHost;
use frank_tools_lanes::tools::wait::WaitMail;
use frank_tools_web::ast::CodeSummarizer;
use frank_tools_web::webfetch::WebfetchTool;
use frank_types::ToolName;
use tokio_util::sync::CancellationToken;

use crate::child_addr;
use crate::local_addr;
use crate::lane_host::RunServices;
use crate::prompt::{doc_page, doc_paths};
use crate::runtime::setup::emit_warning;

/// What a run's tools build from: its loaded settings and the global layer, the bash config the run
/// resolved, the stream options its judge opens with, and the two tables derived from the settings.
pub(crate) struct RunConfig {
    settings: Settings,
    global: Settings,
    bash: BashConfig,
    stream: StreamOptions,
    languages: LanguageTable,
    spill: SpillConfig,
    hosts: HostPlan,
}

impl RunConfig {
    pub(crate) fn new(
        settings: Settings,
        global: Settings,
        bash: BashConfig,
        stream: StreamOptions,
        cwd: &Path,
    ) -> Result<Self> {
        let languages = LanguageTable::parse(&settings.get::<AstSettings>().languages)?;
        let hosts = HostPlan::build(&host_settings(settings.get::<ToolsSettings>()), &bash, cwd)?;
        let spill = SpillConfig {
            spill_dir: bash.spill_dir.clone(),
            spill_file_prefix: bash.spill_file_prefix.clone(),
            spill_file_extension: bash.spill_file_extension.clone(),
            spill_max_bytes: bash.spill_max_bytes,
            spill_max_total_bytes: bash.spill_max_total_bytes,
            spill_retain_secs: bash.spill_retain_secs,
            spill_protect_secs: bash.spill_protect_secs,
        };
        Ok(Self {
            settings,
            global,
            bash,
            stream,
            languages,
            spill,
            hosts,
        })
    }
}

impl AsRef<Settings> for RunConfig {
    fn as_ref(&self) -> &Settings {
        &self.settings
    }
}

impl AsRef<HostPlan> for RunConfig {
    fn as_ref(&self) -> &HostPlan {
        &self.hosts
    }
}

impl AsRef<LspSettings> for RunConfig {
    fn as_ref(&self) -> &LspSettings {
        self.settings.get::<LspSettings>()
    }
}

impl AsRef<WebfetchSettings> for RunConfig {
    fn as_ref(&self) -> &WebfetchSettings {
        self.settings.get::<WebfetchSettings>()
    }
}

impl AsRef<WebSearchSettings> for RunConfig {
    fn as_ref(&self) -> &WebSearchSettings {
        self.settings.get::<WebSearchSettings>()
    }
}

impl AsRef<MemorySettings> for RunConfig {
    fn as_ref(&self) -> &MemorySettings {
        self.settings.get::<MemorySettings>()
    }
}

impl AsRef<LanguageTable> for RunConfig {
    fn as_ref(&self) -> &LanguageTable {
        &self.languages
    }
}

impl AsRef<SpillConfig> for RunConfig {
    fn as_ref(&self) -> &SpillConfig {
        &self.spill
    }
}

/// One tool in the table: a base tool from `frank-tools`, or a pack tool built over the run's
/// settings and services.
enum Source {
    Base(&'static Entry),
    Pack(frank_tool_api::api::ToolEntry<RunConfig, RunServices>),
}

impl Source {
    fn name(&self) -> ToolName {
        match self {
            Source::Base(entry) => entry.name,
            Source::Pack(entry) => entry.name,
        }
    }

    fn read_only(&self) -> bool {
        match self {
            Source::Base(entry) => entry.read_only,
            Source::Pack(entry) => entry.read_only,
        }
    }
}

/// The table in the old tree's built-in order.
fn table() -> &'static [Source] {
    static TABLE: OnceLock<Vec<Source>> = OnceLock::new();
    TABLE.get_or_init(|| {
        vec![
            Source::Base(&frank_tools::read::ENTRY),
            Source::Base(&frank_tools::grep::ENTRY),
            Source::Pack(frank_tools_web::ast_grep::entry()),
            Source::Base(&frank_tools::find::ENTRY),
            Source::Base(&frank_tools::ls::ENTRY),
            Source::Base(&frank_tools::edit::ENTRY),
            Source::Base(&frank_tools::write::ENTRY),
            Source::Base(&frank_tools::bash::ENTRY),
            Source::Base(&frank_tools::jobs::ENTRY),
            Source::Pack(frank_tools_lanes::tools::wait::entry()),
            Source::Base(&frank_tools::todo::ENTRY),
            Source::Base(&frank_tools::context_notes::ENTRY),
            Source::Base(&frank_tools::checkpoint::ENTRY),
            Source::Base(&frank_tools::checkpoint::REWIND_ENTRY),
            Source::Base(&frank_tools::checkpoint::NEW_CONTEXT_ENTRY),
            Source::Base(&frank_tools::checkpoint::COMPACT_ENTRY),
            Source::Pack(frank_tools_lanes::tools::ask::entry()),
            Source::Pack(frank_tools_lanes::tools::preview::entry()),
            Source::Pack(frank_tools_lanes::tools::hub::entry()),
            Source::Pack(frank_tools_lanes::tools::task::entry()),
            Source::Pack(frank_tools_web::webfetch::entry()),
            Source::Pack(frank_tools_web::web_search::entry()),
            Source::Pack(frank_lsp::tool::entry()),
            Source::Pack(frank_memory::tools::memory::entry()),
            Source::Pack(frank_tools_lanes::tools::board::list_entry()),
            Source::Pack(frank_tools_lanes::tools::board::add_entry()),
            Source::Pack(frank_tools_lanes::tools::board::claim_entry()),
            Source::Pack(frank_tools_lanes::tools::board::update_entry()),
            Source::Pack(frank_tools_lanes::tools::report_write::entry()),
            Source::Base(&frank_tools::snapshot::ENTRY),
            Source::Pack(frank_tools_web::ast::rewrite_entry()),
            Source::Pack(frank_tools_web::ast::block_entry()),
            Source::Pack(frank_tools_lanes::tools::yield_tool::entry()),
            Source::Pack(frank_memory::tools::history::entry()),
            Source::Pack(frank_memory::tools::kb::entry()),
            Source::Pack(frank_tools_web::browser::entry()),
            Source::Pack(frank_tools_web::computer::snapshot_entry()),
            Source::Pack(frank_tools_web::computer::click_entry()),
            Source::Pack(frank_tools_web::computer::type_entry()),
            Source::Pack(frank_tools_web::computer::windows_entry()),
            Source::Pack(frank_tools_web::computer::screenshot_entry()),
            Source::Pack(frank_tools_web::computer::key_entry()),
            Source::Pack(frank_tools_web::computer::scroll_entry()),
            Source::Pack(frank_tools_web::computer::set_value_entry()),
            Source::Pack(frank_tools_web::computer::run_entry()),
            Source::Pack(frank_tools_lanes::tools::vibe::spawn_entry()),
            Source::Pack(frank_tools_lanes::tools::vibe::send_entry()),
            Source::Pack(frank_tools_lanes::tools::vibe::wait_entry()),
            Source::Pack(frank_tools_lanes::tools::vibe::kill_entry()),
            Source::Pack(frank_tools_lanes::tools::vibe::list_entry()),
            Source::Pack(generate_image_entry()),
            Source::Pack(tts_entry()),
        ]
    })
}

fn find(name: &str) -> Option<&'static Source> {
    table().iter().find(|source| source.name().as_str() == name)
}

/// The names of the tool table, in table order.
pub(crate) fn names() -> impl Iterator<Item = ToolName> {
    table().iter().map(Source::name)
}

/// The built-in tool name an alias stands for, or `None` for a name that is not an alias. The name
/// lists and the model's calls both resolve through this one table.
pub(crate) fn alias(name: &str) -> Option<&'static str> {
    match name {
        "glob" => Some(frank_tools::find::NAME.as_str()),
        _ => None,
    }
}

/// The tool a name stands for, or `None` for a name that is no tool of this build.
pub(crate) fn lookup(name: &str) -> Option<ToolName> {
    let name = alias(name).unwrap_or(name);
    names().find(|tool| tool.as_str() == name)
}

/// Whether the run's read-only set (pi's `createReadOnlyToolDefinitions`) keeps `name`.
pub(crate) fn is_read_only(name: ToolName) -> bool {
    find(name.as_str()).is_some_and(Source::read_only)
}

/// The catalog the run's tool filter reads: every tool in the table.
pub fn catalog() -> Catalog {
    Catalog {
        lookup,
        read_only: is_read_only,
    }
}

/// The prompt's view of the active tools, keyed by each definition's own name.
pub struct PromptTools<'a> {
    pub selected: Vec<&'a str>,
    /// The names the model is not sent a schema for, which the prompt marks `(device)`.
    pub devices: Vec<&'a str>,
    pub snippets: std::collections::HashMap<&'a str, &'a str>,
}

pub fn prompt_tools(definitions: &[ToolDefinition]) -> PromptTools<'_> {
    let mut tools = PromptTools {
        selected: Vec::with_capacity(definitions.len()),
        devices: Vec::new(),
        snippets: std::collections::HashMap::new(),
    };
    for definition in definitions {
        let name = definition.tool.definition().name.as_str();
        tools.selected.push(name);
        if !definition.tool.offered() {
            tools.devices.push(name);
        }
        // A tool with no snippet still needs a purpose line: its description's first line.
        let purpose = definition.prompt_snippet.or_else(|| {
            definition
                .tool
                .definition()
                .description
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
        });
        if let Some(purpose) = purpose {
            tools.snippets.insert(name, purpose);
        }
    }
    tools
}

/// The names in `active`, a list the run's gate has already cut, that the run mounts as `fr://`
/// devices: the ones `lazy` (the deferred names, `Devices::deferred`: `tools.lazy`, plus
/// `tools.laneLazy` in a lane) lists, when `active` also carries `write`, the tool that runs a device.
/// `read` and `write` carry that transport and are never devices. A tool whose gate is closed
/// (`web_search` without `webSearch.model`) is not built, so it is not mounted either way.
/// `active_definitions` mounts exactly these; `frank seats` marks by the same filter, in
/// `frank-tools-lanes` (`seat_devices`).
pub(crate) fn device_names(active: &[ToolName], lazy: &[String]) -> Vec<ToolName> {
    if !active.contains(&frank_tools::write::NAME) {
        return Vec::new();
    }
    active
        .iter()
        .copied()
        .filter(|name| {
            lazy.iter().any(|lazy| lazy == name.as_str())
                && !device::TRANSPORT.contains(&name.as_str())
        })
        .collect()
}

/// The docs seam `docs://` reads through: Frank's embedded docs pages.
struct DocTable;

impl DocLookup for DocTable {
    fn page(&self, path: &str) -> Option<&str> {
        doc_page(path)
    }

    fn paths(&self) -> Vec<&str> {
        doc_paths().collect()
    }
}

/// The judge `find query` ranks files with. It opens the judge per search, as `Judge::open` does.
struct FindJudge {
    settings: FindToolSettings,
    agent_dir: PathBuf,
    archive_path: Option<String>,
    options: StreamOptions,
    disabled: Vec<String>,
    judge: JudgeSettings,
    credentials: JudgeSettings,
    mask: Option<frank_judge::Mask>,
}

impl QueryJudge for FindJudge {
    fn search<'a>(
        &'a self,
        query: &'a str,
        extra: &'a [String],
        files: Vec<(String, PathBuf)>,
        cancel: &'a CancellationToken,
        deadline: Option<std::time::Instant>,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let model = frank_tools_web::semantic::JudgeModel::new(
                &self.settings,
                &self.agent_dir,
                self.archive_path.as_deref(),
                self.options,
                &self.disabled,
                &self.judge,
                &self.credentials,
                self.mask.as_ref(),
            );
            frank_tools_web::semantic::Judge::open(&model)?
                .search(query, extra, files, cancel, deadline)
                .await
        })
    }
}

/// The host settings a run's `HostPlan` is built from. The overrides keep the order a run's
/// tools are built in, so a plan reads the same every time; an empty override inherits `host`.
fn host_settings(tools: &ToolsSettings) -> frank_machine::host::ToolHostSettings {
    frank_machine::host::ToolHostSettings {
        host: tools.host.clone(),
        host_dir: tools.host_dir.clone(),
        overrides: [
            (frank_tool_api::names::BASH, &tools.bash),
            (frank_tool_api::names::READ, &tools.read),
            (frank_tool_api::names::WRITE, &tools.write),
            (frank_tool_api::names::EDIT, &tools.edit),
            (frank_tool_api::names::FIND, &tools.find),
        ]
        .into_iter()
        .map(|(name, override_)| (name, override_.host.clone()))
        .collect(),
    }
}

/// The base tools' config: the bash config with the interceptors of the tools `active` names, the
/// tool tuning and the host plan the bash config and the cwd make.
fn base_config(config: &RunConfig, cwd: &Path, active: &[ToolName]) -> Result<Config> {
    let mut bash = config.bash.clone();
    bash.interceptor_patterns
        .retain(|(tool, _)| lookup(tool).is_some_and(|name| active.contains(&name)));
    let hosts = HostPlan::build(
        &host_settings(config.settings.get::<ToolsSettings>()),
        &bash,
        cwd,
    )?;
    Ok(Config {
        bash,
        tools: ToolTuning {
            read: config.settings.get::<ReadToolSettings>().clone(),
            find: config.settings.get::<FindToolSettings>().clone(),
            grep_max_read_bytes: config.settings.get::<ToolsSettings>().grep_max_read_bytes,
            walk_concurrency: config.settings.get::<ToolsSettings>().walk_concurrency,
            walk_deadline_secs: config.settings.get::<ToolsSettings>().walk_deadline_secs,
        },
        hosts,
        catalog: frank_tools::catalog(),
        factory: config.settings.get::<frank_settings::factory::FactorySettings>().enabled,
        research_online: config.settings.get::<frank_settings::research::ResearchSettings>().online,
    })
}

/// The base tools' services, from the run's `RunServices` and settings. The child schemes and the
/// child mail come from the run's `Subagents`; the jobs `wait` mail is this agent's hub mount.
fn base_services(env: &ToolEnv<'_, RunConfig, RunServices>) -> Result<Services> {
    let config = env.config;
    let languages: &LanguageTable = config.as_ref();
    let services = &env.host.services;
    let mut schemes = local_addr::schemes(
        &services.skills,
        &services.playbooks,
        &services.rules,
        env.agent_dir,
        config.settings.get::<AddrSettings>(),
        config.settings.get::<MemorySettings>(),
    )?;
    let child_mail = match services.subagents.as_ref() {
        Some(subagents) => {
            schemes.extend(child_addr::schemes(
                subagents,
                config.settings.get::<AddrSettings>().history_messages,
            ));
            Some(child_addr::mail(subagents))
        }
        None => None,
    };
    Ok(Services {
        todo: services.todo.clone(),
        session: services.session().cloned(),
        jobs: Arc::clone(services.jobs()),
        devices: Rc::clone(services.devices()),
        conflicts: Arc::clone(&services.conflicts),
        shell: services.shell.clone(),
        docs: Some(Rc::new(DocTable)),
        schemes,
        url_reader: Some(Rc::new(WebfetchTool::new(
            config.settings.get::<WebfetchSettings>(),
            env.text.common.aborted.clone(),
        ))),
        summarizer: Some(Rc::new(CodeSummarizer::new(languages))),
        find_judge: Some(Rc::new(FindJudge {
            settings: config.settings.get::<FindToolSettings>().clone(),
            agent_dir: env.agent_dir.to_path_buf(),
            archive_path: config
                .settings
                .get::<SessionSearchSettings>()
                .archive_path
                .clone(),
            options: config.stream,
            disabled: config.global.disabled_providers.clone(),
            judge: config.settings.get::<JudgeSettings>().clone(),
            credentials: config.global.get::<JudgeSettings>().clone(),
            mask: crate::secrets::for_session(
                config.settings.get::<frank_settings::secrets::SecretsSettings>(),
                env.agent_dir,
                env.cwd,
            )?
            .map(|secrets| {
                std::sync::Arc::new(move |text: &str| secrets.obfuscate(text))
                    as frank_judge::Mask
            }),
        })),
        child_mail,
        lanes: services.subagents.clone().map(|lanes| lanes as Rc<dyn LaneWatcher>),
        mail: services.msg().map(|mount| {
            Rc::new(WaitMail {
                hub: mount.hub.clone(),
                agent: mount.agent.clone(),
            }) as Rc<dyn MailWatcher>
        }),
        warn: Some(Rc::new(emit_warning)),
    })
}

fn generate_image_entry() -> frank_tool_api::api::ToolEntry<RunConfig, RunServices> {
    frank_tool_api::api::ToolEntry {
        name: frank_tool_media::media::GENERATE_IMAGE,
        build: |env| build_media(frank_tool_media::media::GENERATE_IMAGE, Kind::Image, "image", "Generate an image", env),
        read_only: false,
        card: frank_tool_api::api::Card::NONE,
    }
}

fn tts_entry() -> frank_tool_api::api::ToolEntry<RunConfig, RunServices> {
    frank_tool_api::api::ToolEntry {
        name: frank_tool_media::media::TTS,
        build: |env| build_media(frank_tool_media::media::TTS, Kind::Speech, "speech", "Generate speech audio", env),
        read_only: false,
        card: frank_tool_api::api::Card::NONE,
    }
}

/// The media tool a model role builds: `image` or `speech` names the `modelRoles` row it runs on, and
/// the row's provider must be enabled. The table's build errors stay errors, as the other packs'.
fn build_media(
    name: ToolName,
    kind: Kind,
    role: &str,
    snippet: &'static str,
    env: &ToolEnv<'_, RunConfig, RunServices>,
) -> Result<Option<ToolDefinition>> {
    let global: &Settings = env.config.as_ref();
    let selector = global
        .model_roles
        .get(role)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("tool `{}` needs modelRoles.{role}", name.as_str()))?;
    let row = frank_ai::catalog::find(selector, env.agent_dir)?;
    if frank_archive::accounts::is_off(&row, &global.disabled_providers) {
        return Ok(None);
    }
    let media = global.get::<MediaSettings>();
    let index = env
        .host
        .handles
        .get::<Arc<dyn PathRefusal + Send + Sync>>()
        .map(|refuser| Arc::clone(&*refuser) as Arc<dyn PathRefusal>);
    let timeout = frank_tool_media::media::timeout_secs_for(kind, media.image_timeout_secs, media.speech_timeout_secs);
    Ok(Some(ToolDefinition {
        tool: Box::new(MediaTool::new(
            kind,
            timeout,
            row,
            env.cwd,
            env.scratch_dir,
            env.sandbox,
            ToolAllowlist::from_filter(&env.host.filter, catalog()),
            index,
        )?),
        prompt_snippet: Some(snippet),
    }))
}

/// The prompt's view of a run's tool definitions, and the definitions of `names` the run's gate
/// keeps, in order. A base tool is built over the base env, a pack tool over `env` itself. A tool
/// whose build returns `None` is left out; a name with no table entry is an error.
pub(crate) fn active_definitions(
    names: &[ToolName],
    env: &ToolEnv<'_, RunConfig, RunServices>,
) -> Result<Vec<ToolDefinition>> {
    let active = env.host.filter.apply(names, catalog());
    let devices = device_names(&active, env.lazy);
    let lazy = |name: ToolName| devices.contains(&name);
    let config = base_config(env.config, env.cwd, &active)?;
    let host = ToolHost {
        branch: env.host.branch.clone(),
        window: env.host.window,
        images: env.host.images,
        filter: Arc::clone(&env.host.filter),
        read_scope: Arc::clone(&env.host.read_scope),
        history: env.host.history.clone(),
        handles: env.host.handles.clone(),
        services: base_services(env)?,
    };
    let base = ToolEnv {
        cwd: env.cwd,
        limits: env.limits,
        scratch_dir: env.scratch_dir,
        depth: env.depth,
        lazy: env.lazy,
        async_threshold_secs: env.async_threshold_secs,
        jobs_active: env.jobs_active,
        offers_task: env.offers_task,
        offers_hub: env.offers_hub,
        lane_without_yield: env.lane_without_yield, gate_handoff: env.gate_handoff,
        can_write: env.can_write,
        lander: env.lander,
        car_gated: env.car_gated,
        landed_base: env.landed_base.clone(),
        trunk: env.trunk.clone(),
        start_head: env.start_head.clone(),
        claim_repos: env.claim_repos.clone(),
        agent_dir: env.agent_dir,
        local_root: env.local_root,
        skills_dir: env.skills_dir,
        text: env.text,
        sandbox: env.sandbox,
        config: &config,
        host: &host,
    };
    let mut definitions = Vec::with_capacity(active.len());
    let offers_load_tools = active.contains(&frank_tools::write::NAME);
    for name in active {
        let Some(source) = find(name.as_str()) else {
            bail!("tool `{}` is not implemented yet", name.as_str());
        };
        let built = match source {
            Source::Base(entry) => (entry.build)(&base)?,
            Source::Pack(entry) => (entry.build)(env)?,
        };
        let Some(definition) = built else {
            continue;
        };
        let definition = if lazy(name) {
            device::mount(definition, env.host.services.devices())
        } else {
            definition
        };
        definitions.push(ToolDefinition {
            tool: Box::new(GatedTool::new(
                definition.tool,
                Arc::clone(&env.host.filter),
                catalog(),
            )),
            ..definition
        });
    }
    // The meta-tool that loads a deferred schema exists only when this run has a device to load. The
    // prompt sentence that names it follows this registration (`inventory` reads the selected list), so
    // an extension device mounted after the prompt is built (`prompt_build.rs` finish, `device::mount_lazy`)
    // does not register it.
    let mounted = env.host.services.devices();
    if offers_load_tools && !mounted.is_empty() {
        definitions.push(ToolDefinition {
            tool: Box::new(frank_tools::load_tools::LoadTools::new(std::rc::Rc::clone(mounted))),
            prompt_snippet: Some(frank_tools::load_tools::PROMPT_SNIPPET),
        });
    }
    Ok(definitions)
}
