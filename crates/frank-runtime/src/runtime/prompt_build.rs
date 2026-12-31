//! Builds the system prompt a run sends: its blocks, the template it renders from, and the root's tool host.

use super::*;
use frank_settings::handoff::HandoffSettings;
use frank_loader::prompt::CustomPrompt;
use frank_settings::tools::WorkMode;

/// The tool host that `frank prompt dump` and `frank role show root --loaded` build the root prompt's
/// tool definitions with: `base_prompt_host` plus the session directory's scopes, the same two scopes
/// `SessionHost::build` sets from the live session, so a run with no live session lists the same
/// device lines.
pub fn root_prompt_host(
    setup: &Setup,
    row: &ModelRow,
) -> Result<ToolHost<crate::lane_host::SessionServices>> {
    let dirs = setup::session_dir(
        None,
        &setup.app.session_dir_env,
        std::env::var(&setup.app.session_dir_env).ok().as_deref(),
        setup.loaded.settings.session_dir.as_deref(),
        &setup.cwd,
        &setup.agent_dir.join(&setup.app.sessions_dir_name),
    )?;
    let mut host = base_prompt_host(setup, row)?;
    if let Some(kb) = kb_scope(setup)? {
        host.handles.put(Arc::new(kb));
    }
    if let Some(scope) = session_scope(setup, &dirs.dir, &dirs.root) {
        host.handles.put(Arc::new(scope));
    }
    host.history = Some(history_scope(setup, &dirs.dir));
    Ok(host)
}

/// The history block one root turn carries: the past user messages of this workspace's session
/// archive that `text` matches, newest first, one row per message, within the
/// `sessionSearch.recallHits` and `sessionSearch.recallMaxBytes` bounds. `session_dir` is the
/// workspace's session directory (its name is the archive's `workspace` label), and `session_file`
/// is the session the turn is in, whose messages the model already reads.
///
/// The search reads the archive built by `frank sessions archive` and nothing else: no model call,
/// no write. An archive that is not there, a message with no word to search for, or a query that
/// fails all return the empty string, so the turn reads exactly as it did before the block existed.
/// The query runs on a blocking thread, because the daemon answers turns on its own.
pub async fn recall_block(
    setup: &Setup,
    session_dir: &Path,
    session_file: Option<&Path>,
    text: &str,
) -> String {
    let settings = setup.loaded.settings.get::<SessionSearchSettings>().clone();
    if !settings.recall {
        return String::new();
    }
    let text = text.to_owned();
    let Some(workspace) = session_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return String::new();
    };
    let agent_dir = setup.agent_dir.clone();
    let dir = session_dir.to_path_buf();
    let exclude = session_file.map(Path::to_path_buf);
    let hits = settings.recall_hits;
    let archive = settings.archive_path.clone();
    let busy_timeout_ms = settings.archive_read_busy_timeout_ms;
    let searched = tokio::task::spawn_blocking(move || {
        let conn = frank_archive::session_archive::open_read_only(
            &agent_dir,
            archive.as_deref(),
            busy_timeout_ms,
        )?;
        frank_archive::session_archive::recall(&conn, &workspace, &dir, &text, hits, exclude.as_deref())
    })
    .await;
    match searched {
        Ok(Ok(hits)) => {
            frank_archive::session_archive::recall_block(&hits, settings.recall_max_bytes)
        }
        _ => String::new(),
    }
}

/// The prompt blocks for `definitions`: their device snippets, `context_files`, `skills` and
/// `rules`, the docs pages, the `SYSTEM.md` and `APPEND_SYSTEM.md` overrides, and the appended text.
/// A child passes its role's selections; the root passes its own context files and no rules.
/// `--system-prompt` replaces `SYSTEM.md`.
/// `--append-system-prompt` replaces `APPEND_SYSTEM.md` rather than following it, as pi does
/// (packages/coding-agent/src/core/resource-loader.ts:663-668). The appended text is
/// `APPEND_SYSTEM.md` only when `--append-system-prompt` is absent, then each `--append-system-prompt`
/// in order, each after a blank line. `extra_append` is a child's role text, which is not appended:
/// `insert_role` puts it first. `doc_pages` are the docs pages to embed, or `None` to leave the block
/// out.
#[allow(clippy::too_many_arguments)]
pub fn build_prompt<'a>(
    setup: &Setup,
    definitions: &[frank_tool_api::api::ToolDefinition],
    skills: &[Skill],
    context_files: &[context::ContextFile],
    rules: &[rules::RuleFile],
    extra_append: Option<impl Into<prompt::RoleText<'a>>>,
    overrides: &RunOverrides,
    doc_pages: Option<&[&str]>,
    lane: Option<&frank_loader::Seat>,
    delegates: bool,
    started: Option<&str>,
) -> Result<prompt::PromptSections> {
    let extra_append: Option<prompt::RoleText<'a>> = extra_append.map(Into::into);
    let active = crate::tool_table::prompt_tools(definitions);
    let texts = setup.prompt_texts()?;
    let seats = seat_names(setup);
    // The working style is the root's: a lane's tools are cut to its seat, so it carries no block.
    // The `tools` and `eval` blocks only say when to reach for `eval`, so they are kept when `eval` is
    // configured or active; `measure` text does not depend on `eval`.
    let eval = frank_tool_api::names::EVAL.as_str();
    let work_mode = lane
        .is_none()
        .then(|| setup.loaded.settings.get::<ToolsSettings>().work_mode)
        .filter(|mode| {
            setup.loaded.settings.default_extension_tools.iter().any(|tool| tool == eval)
                || active.selected.contains(&eval)
                || matches!(mode, WorkMode::Measure)
        });
    // A replace-mode seat's prompt is its `extra_append` text alone, with no template, context,
    // skills, rules, memory or playbook list. The cwd and the numeric caps still apply.
    if lane.is_some_and(|seat| matches!(seat.persona_mode, frank_loader::PersonaMode::Replace)) {
        let no_snippets = std::collections::HashMap::new();
        let mut sections = prompt::build(&PromptInput {
            cwd: &setup.cwd,
            selected_tools: &active.selected,
            delegates,
            device_tools: &active.devices,
            tool_snippets: &no_snippets,
            prompt_guidelines: &[],
            doc_pages: None,
            append_system_prompt: None,
            custom_prompt: extra_append
                .map(|text| CustomPrompt::Literal(text.role.into_owned()))
                .as_ref(),
            context_files: &[],
            context_max_bytes: setup.loaded.settings.context_max_bytes,
            skills: &[],
            skill_description_chars: setup.loaded.settings.skill_description_chars,
            playbook_files: &[],
            rules: &[],
            memory: Some(""),
            offered_agents: &seats.offered,
        }, &texts, setup.loaded.settings.get::<PromptSettings>().tools_inventory, work_mode, false)?;
        prompt::drop_disabled_sections(&mut sections, &setup.loaded.settings);
        return Ok(sections);
    }
    let project_config = setup.project_config();
    // A lane's prompt is its own template (or the base prompt) plus what its seat selects. The
    // root's SYSTEM.md or SYSTEM_TEMPLATE.md, its memory and its playbook list are written for the
    // root chat.
    let custom_prompt: Option<CustomPrompt> = match &overrides.system_prompt {
        Some(text) => Some(CustomPrompt::Literal(prompt_argument(text)?)),
        None if lane.is_some() => template_prompt(setup, &active, lane, &texts, started, &seats)?,
        None => match override_file(
            prompt::SYSTEM_FILE,
            project_config.as_deref(),
            &setup.agent_dir,
        )? {
            Some(text) => Some(CustomPrompt::Literal(text)),
            None => template_prompt(setup, &active, None, &texts, started, &seats)?,
        },
    };
    let file_append = if overrides.append_system_prompt.is_empty() {
        append_text(setup, lane)?
    } else {
        None
    };
    let extra = overrides
        .append_system_prompt
        .iter()
        .map(|text| prompt_argument(text))
        .collect::<Result<Vec<String>>>()?;
    // The profile's instruction set reads as an addendum, after a user's APPEND_SYSTEM.md, so a
    // child sees its profile in the addendum and its role above everything.
    let instructions = setup
        .selected_profile()
        .instructions
        .iter()
        .map(|instruction: &frank_loader::profile::Instruction| instruction.text.clone())
        .collect::<Vec<_>>()
        .join("\n\n");
    let appended: Vec<String> = file_append
        .into_iter()
        .chain((!instructions.is_empty()).then_some(instructions))
        .chain(extra)
        .collect();
    let append_system_prompt = (!appended.is_empty()).then(|| appended.join("\n\n"));
    // A store that cannot be read costs the session its memory block, never its prompt.
    let memory = if lane.is_some() || !active.selected.contains(&"memory") {
        String::new()
    } else {
        frank_memory::memory::injected(
            &setup.agent_dir,
            &setup.cwd,
            setup.loaded.settings.get::<MemorySettings>(),
            &frank_memory::memory::MemoryTexts {
                guidance: texts.get(prompt::Text::MemoryGuidance).to_owned(),
                extract_system: texts.get(prompt::Text::MemoryExtractSystem).to_owned(),
                extract_input: texts.get(prompt::Text::MemoryExtractInput).to_owned(),
            },
        )
        .unwrap_or_default()
    };
    // Lanes get the playbook list too: every brief's `playbook:` line points into it.
    let playbook_files = setup
        .playbooks_collecting(&mut Vec::new())
        .unwrap_or_default()
        .iter()
        .map(|playbook| playbook.path().to_owned())
        .collect::<Vec<_>>();
    // The handoff note loads for a root session only, next to the memory block.
    let handoff = if lane.is_none() {
        setup.handoff_note()
    } else {
        None
    };
    let mut sections = prompt::build(&PromptInput {
        cwd: &setup.cwd,
        selected_tools: &active.selected,
        delegates,
        device_tools: &active.devices,
        tool_snippets: &active.snippets,
        prompt_guidelines: &[],
        doc_pages,
        append_system_prompt: append_system_prompt.as_deref(),
        custom_prompt: custom_prompt.as_ref(),
        context_files,
        context_max_bytes: setup.loaded.settings.context_max_bytes,
        skills,
        skill_description_chars: setup.loaded.settings.skill_description_chars,
        playbook_files: &playbook_files,
        rules,
        memory: Some(&memory),
        offered_agents: &seats.offered,
    }, &texts, setup.loaded.settings.get::<PromptSettings>().tools_inventory, work_mode, lane.is_none())?;
    // A child's role is its identity, so it reads before the template, the tools and the shared
    // rules. It goes in as its own block, once: the role is never also an addendum.
    if let Some(role) = extra_append {
        prompt::insert_role(&mut sections, role);
    }
    prompt::drop_disabled_sections(&mut sections, &setup.loaded.settings);
    if let Some(note) = &handoff {
        prompt::insert_handoff(
            &mut sections,
            note,
            setup.loaded.settings.get::<HandoffSettings>().max_tokens,
            &texts,
        );
    }
    // The root packet loads for a root session only, at the handoff note's place. A missing file is no packet.
    if lane.is_none()
        && let Some(packet) = root_context(&setup.agent_dir)
    {
        prompt::insert_root_context(&mut sections, &packet);
    }
    Ok(sections)
}

/// The text of `daemon/root-context.md` under the agent directory, written by `tools/root-context.py
/// --write`. `None` when the file is absent or empty. A file that cannot be read costs the session its
/// packet, never its prompt, the same as the memory block.
pub fn root_context(agent_dir: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(agent_dir.join("daemon").join("root-context.md")).ok()?;
    (!text.trim().is_empty()).then_some(text)
}

/// The `project_context` section's name, the instruction file block a running chat keeps as it read it.
pub(super) const PROJECT_CONTEXT: &str = "project_context";

/// The `project_context` text a prompt carries: its own section, or, in a resumed chat's stored prompt (one
/// `frozen` section), the block between its tags. `None` when it carries none.
pub(super) fn project_text(sections: &prompt::PromptSections) -> Option<String> {
    sections
        .0
        .iter()
        .find(|section| section.name == PROJECT_CONTEXT)
        .map(|section| section.text.clone())
        .or_else(|| {
            // A resumed chat holds its stored prompt as one section; the block keeps its tags there.
            let text = &sections.0.iter().find(|section| section.name == "frozen")?.text;
            let start = text.find("<project_context>\n")?;
            let end = text.rfind("\n</project_context>")? + "\n</project_context>".len();
            text.get(start..end).map(str::to_owned)
        })
}

/// Gives a prompt rebuilt inside a running chat the `project_context` text the chat last read (`read`), or
/// none when it read none, so the instruction files stay as the chat read them. `max_bytes` is
/// `contextMaxBytes` now: a text that no longer matches that budget gives way to the rebuilt one.
pub(super) fn keep_instructions(sections: &mut prompt::PromptSections, read: Option<&str>, max_bytes: usize) {
    // A block cut to a budget names it (`plan_context`'s marker).
    let fits = read.is_none_or(|text| match text.rsplit_once("Workspace instruction budget ") {
        Some((_, rest)) => rest.split(' ').next() == Some(max_bytes.to_string().as_str()),
        None => max_bytes == 0 || text.len() <= max_bytes,
    });
    if !fits {
        return;
    }
    sections.0.retain(|section| section.name != PROJECT_CONTEXT);
    if let Some(text) = read {
        let at = sections
            .0
            .iter()
            .position(|section| {
                matches!(section.name, "root_context" | "handoff_note" | "memory" | "task_context" | "cwd")
            })
            .unwrap_or(sections.0.len());
        sections.0.insert(at, frank_loader::prompt::Section { name: PROJECT_CONTEXT, text: text.to_owned() });
    }
}

/// Mounts the lazy extension tools of a run as `fr://` devices and appends their lines to the
/// prompt, returning the direct tools the run keeps. A run and `prompt dump` finish the root prompt
/// here, so the dump lists the sections and definitions a run sends.
pub fn finish(
    direct: Vec<Box<dyn AgentTool>>,
    lazy: &[String],
    devices: &Rc<frank_tools::device::Devices>,
    write_present: bool,
    sections: &mut prompt::PromptSections,
    texts: &prompt::PromptTexts,
) -> Vec<Box<dyn AgentTool>> {
    let (direct, device_lines) = frank_tools::device::mount_lazy(direct, lazy, devices, write_present);
    prompt::append_device_lines(sections, &device_lines, texts);
    direct
}

impl Chat {
    /// Carries the loads of the devices the agent runs on to `devices`, which a swap that rebuilds
    /// only `definitions` built (a prompt refresh, a model or flag switch). A device of the old map
    /// the swap does not rebuild (an extension or MCP device) is still held by the agent, so it stays.
    pub(super) fn carry_devices(
        &self,
        devices: &frank_tools::device::Devices,
        definitions: &[frank_tool_api::api::ToolDefinition],
    ) {
        let mut rebuilt: Vec<&str> = definitions
            .iter()
            .map(|definition| definition.tool.definition().name.as_str())
            .collect();
        // Every built-in is governed by the rebuild, mounted or not: a denied or revoked built-in is
        // not carried over from the old map, so it stays unreachable on the next turn.
        rebuilt.extend(crate::tool_table::names().map(|name| name.as_str()));
        devices.carry_from(&self.devices.borrow(), &rebuilt);
    }

    /// The offered list the freeze stores: the agent's, less the devices `load_tools` loaded. A load
    /// survives a rebuild (`carry_devices`), so leaving it out here keeps it out of the stored list,
    /// and a resume offers only what its own run loads.
    pub(super) fn frozen_tools(&self) -> Vec<frank_types::Tool> {
        let loaded = self.devices.borrow().loaded_names();
        let mut tools = self.agent.offered_list();
        tools.retain(|tool| !loaded.contains(&tool.name));
        tools
    }
}

/// The root prompt as `prompt dump` and `role show root --loaded` finish it: the device lines of the
/// root's granted tools on the sections `system_prompt` built. The registry is process-free, so
/// neither command starts a process.
pub fn finish_root(
    setup: &Setup,
    host: &ToolHost<crate::lane_host::SessionServices>,
    definitions: &[frank_tool_api::api::ToolDefinition],
    sections: &mut prompt::PromptSections,
    texts: &prompt::PromptTexts,
) {
    let grants = &setup.loaded.settings.default_extension_tools;
    finish_grants(setup, host, definitions, grants, sections, texts);
}

/// Marks a dump's host as a new lane's, as `lane_surface` marks a lane's before it builds its
/// definitions, so `tools.laneLazy` is deferred and `load_tools` left out. A new lane has sent no
/// schema yet. Call it before `Setup::definitions`.
pub fn mark_new_lane(host: &ToolHost<crate::lane_host::SessionServices>) {
    host.services.devices.set_lane(Default::default());
}

/// `finish_root` for any `grants`: mounts the lazy ones as devices and returns the extension tools a
/// run with those grants keeps beside its built-in definitions.
pub fn finish_grants(
    setup: &Setup,
    host: &ToolHost<crate::lane_host::SessionServices>,
    definitions: &[frank_tool_api::api::ToolDefinition],
    grants: &[String],
    sections: &mut prompt::PromptSections,
    texts: &prompt::PromptTexts,
) -> Vec<Box<dyn AgentTool>> {
    let registry =
        Registry::process_free(&setup.loaded.settings, grants, &setup.cwd, setup.trusted);
    let direct = root_grants(&registry, "root", grants, &mut Vec::new());
    let tool_settings = setup.loaded.settings.get::<ToolsSettings>();
    let lazy = host.services.devices.deferred(&tool_settings.lazy, &tool_settings.lane_lazy);
    let write_present = definitions
        .iter()
        .any(|definition| definition.tool.definition().name == "write");
    finish(direct, &lazy, &host.services.devices, write_present, sections, texts)
}

/// The root seat's skills from its `skills.toml`; neither autoload nor catalog = every skill.
pub fn root_skills(
    generation: &Generation,
    warnings: &mut Vec<String>,
) -> frank_loader::skills::RoleSkills {
    let all = &generation.skills;
    let seat = generation
        .seats
        .seats
        .iter()
        .find(|seat| seat.name == frank_tool_api::ROOT_ROLE);
    let (autoload, catalog) = match seat {
        Some(seat) => (
            seat.spec.skills_autoload.as_deref(),
            seat.skills_catalog.as_deref(),
        ),
        None => (None, None),
    };
    if autoload.is_none() && catalog.is_none() {
        let all_vec = all.to_vec();
        return frank_loader::skills::RoleSkills {
            listed: all_vec.clone(),
            catalog: all_vec,
        };
    }
    skills::for_role(all, autoload, catalog, warnings)
}

/// The root agent's prompt: `build_prompt` with the setup's own context files and no role rules; the
/// root seat's `context_sections` narrows the agent-dir `AGENTS.md`, no list = unchanged files.
#[allow(clippy::too_many_arguments)]
pub fn system_prompt(
    setup: &Setup,
    definitions: &[frank_tool_api::api::ToolDefinition],
    skills: &[Skill],
    rules: &[frank_loader::rules::RuleFile],
    extra_append: Option<&str>,
    overrides: &RunOverrides,
    doc_pages: Option<&[&str]>,
    started: Option<&str>,
) -> Result<prompt::PromptSections> {
    let context_files = crate::context_sections::root_context_files(setup);
    build_prompt(
        setup,
        definitions,
        skills,
        &context_files,
        rules,
        extra_append.map(prompt::RoleText::from),
        overrides,
        doc_pages,
        None,
        true,
        started,
    )
}

/// The text of a `--system-prompt` or `--append-system-prompt` value: the file's text when the
/// value names an existing file, else the value itself. A file that exists but cannot be read is
/// an error.
fn prompt_argument(text: &str) -> Result<String> {
    let path = Path::new(text);
    if !path.is_file() {
        return Ok(text.to_owned());
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => bail!("cannot read {}: {error}", path.display()),
    };
    let decoded = String::from_utf8_lossy(&bytes);
    Ok(decoded
        .strip_prefix('\u{feff}')
        .unwrap_or(&decoded)
        .to_owned())
}

/// The file `name` in the root seat folder: the project's copy when the project is trusted and has
/// one, else the agent directory's, else `None`. The safe floor reads neither. The folder is
/// `<rolesDir>/root`, so the `rolesDir` setting names it as it names every other seat folder.
pub fn root_file_path(setup: &Setup, name: &str) -> Option<PathBuf> {
    if safe::active() {
        return None;
    }
    let roles = &setup.role_roots().roles;
    let in_base = |base: &Path| base.join(roles).join(frank_tool_api::ROOT_ROLE).join(name);
    setup
        .project_config()
        .map(|base| in_base(&base))
        .filter(|path| path.exists())
        .or_else(|| Some(in_base(&setup.agent_dir)).filter(|path| path.exists()))
}

/// The text of `root_file_path(name)`, read as `override_file` reads an override file.
fn root_file_text(setup: &Setup, name: &str) -> Result<Option<String>> {
    let Some(path) = root_file_path(setup, name) else {
        return Ok(None);
    };
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(Some(
        text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned(),
    ))
}

/// The template file a prompt renders from: for the root, the root seat folder's `system.md` first, else
/// `SYSTEM_TEMPLATE.md`; for a lane, the `templates/<name>.md` its seat's `template` names, else its
/// seat folder's `SYSTEM_TEMPLATE.md`, else `SUBAGENT_TEMPLATE.md`. `None` when no such file exists.
pub fn template_path(setup: &Setup, seat: Option<&frank_loader::Seat>) -> Option<PathBuf> {
    let project_config = setup.project_config();
    match seat {
        None => root_file_path(setup, prompt::ROOT_SYSTEM_FILE).or_else(|| {
            override_file_path(
                prompt::SYSTEM_TEMPLATE_FILE,
                project_config.as_deref(),
                &setup.agent_dir,
            )
        }),
        Some(seat) => seat
            .template
            .as_ref()
            .and_then(|name| {
                override_file_path(
                    &format!("{}/{name}.md", prompt::TEMPLATES_DIR),
                    project_config.as_deref(),
                    &setup.agent_dir,
                )
            })
            .or_else(|| {
                seat.dir
                    .as_ref()
                    .map(|dir| dir.join(prompt::SYSTEM_TEMPLATE_FILE))
                    .filter(|path| path.exists() && !safe::active())
            })
            .or_else(|| {
                override_file_path(
                    prompt::SUBAGENT_TEMPLATE_FILE,
                    project_config.as_deref(),
                    &setup.agent_dir,
                )
            }),
    }
}

/// The addendum text a prompt reads: a root takes the root seat folder's `append.md` first, then
/// `APPEND_SYSTEM.md`; a lane reads `APPEND_SYSTEM.md` alone, never the root's file.
fn append_text(setup: &Setup, lane: Option<&frank_loader::Seat>) -> Result<Option<String>> {
    if lane.is_none() {
        if let Some(text) = root_file_text(setup, prompt::ROOT_APPEND_FILE)? {
            return Ok(Some(text));
        }
    }
    override_file(
        prompt::APPEND_FILE,
        setup.project_config().as_deref(),
        &setup.agent_dir,
    )
}

/// The addendum file the root's prompt reads, for a dump that names it: the root seat folder's
/// `append.md` first, then `APPEND_SYSTEM.md`, the order `append_text` reads them in.
pub fn root_append_path(setup: &Setup) -> Option<PathBuf> {
    root_file_path(setup, prompt::ROOT_APPEND_FILE).or_else(|| {
        override_file_path(
            prompt::APPEND_FILE,
            setup.project_config().as_deref(),
            &setup.agent_dir,
        )
    })
}

/// The seat names a prompt reads: every loaded seat, and the ones this run offers.
struct SeatNames {
    loaded: Vec<String>,
    offered: Vec<String>,
}

/// Reads the seat folders once for a prompt build. A setup holds no seat list, so this is the
/// loader's read, not a copy of the generation's; a build reads each seat folder once.
fn seat_names(setup: &Setup) -> SeatNames {
    let seats = frank_loader::Seats::load(&setup.role_roots());
    let enabled = &setup.loaded.settings.enabled_agents;
    let factory = setup.loaded.settings.get::<FactorySettings>().enabled;
    SeatNames {
        loaded: seats.seats.iter().map(|seat| seat.name.clone()).collect(),
        offered: seats
            .seats
            .iter()
            .filter(|seat| seat.offered(enabled, factory))
            .map(|seat| seat.name.clone())
            .collect(),
    }
}

/// `{{workers}}`: the seats a lane may hand work to, from its seat's `spawns`, comma separated.
/// A name of a loaded seat that is not offered is left out. Empty when the lane has no `task` tool
/// (a seat whose `spawns` permits none gets no `task`), so
/// `{{#if workers}}` and `{{#if solo}}` switch between a lane that fans out and one that works alone.
fn lane_workers(
    seat: &frank_loader::Seat,
    active: &crate::tool_table::PromptTools<'_>,
    seats: &SeatNames,
) -> String {
    if !active.selected.contains(&frank_tools_lanes::tools::task::NAME.as_str()) {
        return String::new();
    }
    match &seat.spawns {
        Some(frank_loader::Spawns::Only(names)) => names
            .iter()
            .filter(|name| !seats.loaded.contains(*name) || seats.offered.contains(*name))
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        _ => "any seat the task tool lists".to_owned(),
    }
}

/// `{{date}}`: the machine's local day on which the session started, read from the session header's
/// `timestamp`, so a prompt rebuilt on a later day, or by a resume, has the same bytes. `None` is a
/// preview with no session, which shows today.
fn prompt_date(started: Option<&str>) -> Result<String> {
    let started = match started {
        Some(text) => chrono::DateTime::parse_from_rfc3339(text)
            .with_context(|| format!("reading the session start time {text:?}"))?
            .with_timezone(&chrono::Local),
        None => chrono::Local::now(),
    };
    Ok(started.format("%Y-%m-%d").to_string())
}

/// The rendered `SYSTEM_TEMPLATE.md`, or `None` when neither the project nor the agent directory
/// has one. The file's `{{cwd}}` and `{{tools}}` come from this run, `{{date}}` from the session's start
/// (see `prompt_date`), `{{user}}` and the `{{#if delegation}}` flag from the `[prompt]` settings, and a template that names any other
/// variable or flag fails the run rather than reaching the model with braces in it.
///
/// For a lane, `seat` names the lane's seat: the template is the seat's `template:` file
/// (`templates/<name>.md`), else the seat folder's `SYSTEM_TEMPLATE.md`, else
/// `SUBAGENT_TEMPLATE.md` from the project or the agent directory. A lane also gets `{{seat}}`,
/// `{{workers}}` and the `{{#if workers}}` and `{{#if solo}}` flags; the root gets none of them. Its
/// tools block follows it unless the rendered template already holds the tool list, and its rules block always follows
/// (see `CustomPrompt`).
fn template_prompt(
    setup: &Setup,
    active: &crate::tool_table::PromptTools<'_>,
    seat: Option<&frank_loader::Seat>,
    texts: &prompt::PromptTexts,
    started: Option<&str>,
    seats: &SeatNames,
) -> Result<Option<CustomPrompt>> {
    let Some(path) = template_path(setup, seat) else {
        return Ok(None);
    };
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let source = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let cwd = setup.cwd.to_string_lossy().replace('\\', "/");
    let inventory = prompt::inventory(
        &active.selected,
        &active.snippets,
        &active.devices,
        texts,
        setup.loaded.settings.get::<PromptSettings>().tools_inventory,
    );
    let date = prompt_date(started)?;
    let globals = setup.loaded.settings.template_globals();
    let mut values = vec![
        ("cwd", cwd.as_str()),
        ("tools", &inventory),
        ("date", &date),
    ];
    let workers = seat
        .map(|seat| lane_workers(seat, active, seats))
        .unwrap_or_default();
    let mut flags = globals.flags().to_vec();
    if let Some(seat) = seat {
        values.push(("seat", seat.name.as_str()));
        values.push(("workers", workers.as_str()));
        flags.push(("workers", !workers.is_empty()));
        flags.push(("solo", workers.is_empty()));
    }
    values.extend(globals.values());
    let rendered = frank_loader::template::render(source, &values, &flags)
        .map_err(|error| anyhow::anyhow!("rendering {}: {error}", path.display()))?;
    if rendered.trim().is_empty() {
        anyhow::bail!(
            "rendering {}: the template renders to nothing",
            path.display()
        );
    }
    let places_tools = rendered.contains(inventory.as_str());
    Ok(Some(CustomPrompt::Template {
        text: rendered,
        places_tools,
    }))
}

/// Applies plan mode, vibe mode, and subagent depth sections to `sections`.
pub fn mode_sections(
    setup: &Setup,
    settings: &frank_settings::Settings,
    mut sections: prompt::PromptSections,
    plan: bool,
    vibe: bool,
    depth: u16,
) -> Result<prompt::PromptSections> {
    if plan {
        let texts = setup.prompt_texts()?;
        sections = plan::with_section(
            sections,
            "plan",
            &plan::instruction(
                &settings.get::<PlanSettings>().instruction,
                &setup.agent_dir,
                &texts,
            )?,
        );
    }
    if vibe {
        sections = plan::with_section(
            sections,
            "vibe",
            include_str!("../../../../assets/prompts/vibe_mode.md"),
        );
    }
    let max_depth = settings.get::<TaskSettings>().max_recursion_depth;
    if depth >= max_depth {
        sections.0.push(frank_loader::prompt::Section {
            name: "subagent_depth",
            text: format!(
                "Subagent depth is {depth}, at the configured maximum of {max_depth}. The task tool is unavailable; complete the assignment without spawning children."
            ),
        });
    }
    prompt::drop_disabled_sections(&mut sections, settings);
    Ok(sections)
}
