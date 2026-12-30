//! The root seat's loaded manifest: one row per prompt block the root seat loads, the blocks and
//! sources `frank prompt dump` prints, built through the same `runtime::system_prompt` call a run
//! uses. `loaded::manifest` is the only caller, so `frank role show root --loaded`, the daemon's
//! panel feed and the chat's strip read one function.
//!
//! Source: old Frank's `frank role show root --loaded` at earlier Frank b134a9536
//! (`frank_cli/src/role_show.rs`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use frank_archive::accounts;
use crate::overrides::RunOverrides;
use crate::prompt::{self, PromptTexts};
use crate::runtime::setup::Setup;
use crate::runtime::{self};
use crate::shared::Shared;
use frank_tools_lanes::tools::task::Subagents;
use anyhow::Result;
use frank_fmt::tokens::count_tokens_exact;
use frank_loader::RoleFolder;
use frank_loader::prompt::plan_context;
use frank_theme::chat_theme;
use frank_types::loader::{LoadedManifest, LoadedMode, LoadedPart};

/// The root manifest: the kernel line and one row per prompt block the root seat loads, each with
/// the source label `frank prompt dump` prints and the exact token count of the block's text.
pub(crate) fn root_manifest(
    setup: &Arc<Setup>,
    shared: &Arc<Shared>,
    kernel: Option<&RoleFolder>,
) -> Result<LoadedManifest> {
    let kernel_line = match kernel {
        Some(folder) => frank_loader::manifest::role(folder).0.kernel,
        None => format!(
            "kernel=- source=built-in; no root folder loaded; {}",
            frank_loader::seed::INIT_HINT
        ),
    };
    let (parts, warnings) = root_parts(setup, shared)?;
    let mut manifest = LoadedManifest::new(kernel_line, parts);
    manifest.diagnostics = warnings;
    Ok(manifest)
}

/// The root seat's prompt blocks as manifest rows, their diagnostics being the warnings the
/// root skills and doc pages raised. The blocks and their sources are the ones
/// `frank prompt dump` prints, built through the same `runtime::system_prompt` call a run uses.
fn root_parts(
    setup: &Arc<Setup>,
    shared: &Arc<Shared>,
) -> Result<(Vec<LoadedPart>, Vec<String>)> {
    let generation = shared.generation();
    let texts = PromptTexts::load(&setup.agent_dir, setup.seed())?;
    let mut names = runtime::setup::resolve_tool_names(&setup.loaded.settings.default_tools)?;
    let row = runtime::default_model_for_run(
        setup,
        &setup.loaded,
        &setup.app,
        &generation.catalog,
        &generation.accounts,
        generation.disabled_providers(),
    )?;
    let thinking = setup.loaded.settings.default_thinking_level;
    let cooldown = setup
        .global_only
        .settings
        .get::<frank_settings::providers::AccountsSettings>()
        .cooldown_policy();
    let route = accounts::route_for_row(
        &row,
        &generation.accounts,
        &setup.agent_dir,
        None,
        cooldown,
        &[],
    )?;
    let subagents = Subagents::new(
        shared.clone(),
        Rc::new(RefCell::new(route)),
        thinking,
        chat_theme::default_task_look()?,
    );
    names.retain(|name| !(subagents.max_depth == 0 && *name == frank_tools_lanes::tools::task::NAME));
    // The request's host carries the run's gate (chat.rs `surface`); the prompt host alone has none.
    let mut host = runtime::root_prompt_host(setup, &row)?;
    (host.filter, host.read_scope) = runtime::setup::tool_gate(setup, &RunOverrides::default())?;
    let mut warnings = Vec::new();
    let root_skills = runtime::root_skills(&generation, &mut warnings);
    let rules: Arc<[frank_loader::rules::RuleFile]> = runtime::setup::load_rules(
        &setup.agent_dir,
        setup.project_config().as_deref(),
        &mut Vec::new(),
    )
    .into();
    let (definitions, _) = setup.definitions(
        &names,
        &host,
        Some(subagents),
        0,
        None,
        None,
        &frank_tools_lanes::tools::yield_tool::LastAssistantText::new(),
        None,
        Vec::new(),
        &[],
        "role-show",
        None,
        Default::default(),
        Some(&generation.catalog),
        Some(Arc::from(root_skills.catalog.as_slice())),
        Arc::clone(&rules),
    )?;
    let doc_pages = setup.doc_pages(None, &mut warnings);
    let root_listed = &root_skills.listed;
    let mut sections = runtime::system_prompt(
        setup,
        &definitions,
        &root_listed,
        &rules,
        None,
        &RunOverrides::default(),
        doc_pages.as_deref(),
        None,
    )?;
    runtime::finish_root(setup, &host, &definitions, &mut sections, &texts);
    let skills_present = sections
        .0
        .iter()
        .any(|section| section.name == "skills" && !section.text.is_empty());
    let sources = block_sources(setup, &definitions, &root_listed, skills_present, &texts);
    let mut parts = Vec::new();
    for section in sections.0.iter().filter(|section| !section.text.is_empty()) {
        let mode = match section.name {
            "preamble" | "tools" | "rules" | "cwd" => LoadedMode::Required,
            _ => LoadedMode::Optional,
        };
        let mut part = LoadedPart::new(
            section.name,
            sources
                .get(section.name)
                .cloned()
                .unwrap_or_else(|| format!("texts/{}.md", section.name)),
            section.text.len(),
            mode,
        );
        part.tokens = Some(count_tokens_exact(&section.text));
        parts.push(part);
    }
    let wire = frank_tool_api::schema::wire_json(&definitions);
    let mut part = LoadedPart::new(
        "tool_schemas",
        "tool definitions: name, description, parameters",
        wire.len(),
        LoadedMode::Required,
    );
    part.tokens = Some(count_tokens_exact(&wire));
    parts.push(part);
    Ok((parts, warnings))
}

/// The source label per prompt block, as `frank prompt dump` prints it.
fn block_sources(
    setup: &Setup,
    definitions: &[frank_tool_api::api::ToolDefinition],
    skills: &[frank_loader::skills::Skill],
    skills_present: bool,
    texts: &PromptTexts,
) -> HashMap<&'static str, String> {
    let active = crate::tool_table::prompt_tools(definitions);
    let bash_only = active.selected.contains(&"bash")
        && !["grep", "find", "ls"]
            .iter()
            .any(|tool| active.selected.contains(tool));
    let mut rules = Vec::new();
    if bash_only {
        rules.push("texts/bash_file_ops.md");
    }
    rules.push("texts/rules.md");
    let mut sources: HashMap<&'static str, String> = HashMap::from([
        ("tools", "texts/tools.md".to_owned()),
        (
            "work_mode",
            format!(
                "texts/work_mode_{}.md",
                setup
                    .loaded
                    .settings
                    .get::<frank_settings::tools::ToolsSettings>()
                    .work_mode
                    .name()
            ),
        ),
        ("rules", rules.join(" + ")),
        ("delegation", "texts/delegation.md".to_owned()),
        ("docs", "texts/docs.md + docs index".to_owned()),
        ("cwd", "process working directory".to_owned()),
        (
            "reply_language",
            "texts/reply_language.md".to_owned(),
        ),
        (
            "preamble",
            override_label(setup, "SYSTEM.md")
                .or_else(|| seat_file_label(setup, prompt::ROOT_SYSTEM_FILE))
                .or_else(|| override_label(setup, prompt::SYSTEM_TEMPLATE_FILE))
                .unwrap_or_else(|| "texts/preamble_root.md".to_owned()),
        ),
        ("project_context", project_context_label(setup, texts)),
    ]);
    if let Some(label) = handoff_note_label(setup) {
        sources.insert("handoff_note", label);
    }
    let mut addendum: Vec<String> = seat_file_label(setup, prompt::ROOT_APPEND_FILE)
        .or_else(|| override_label(setup, prompt::APPEND_FILE))
        .into_iter()
        .collect();
    addendum.extend(
        setup
            .selected_profile()
            .instructions
            .iter()
            .map(|instruction| instruction.source.clone()),
    );
    if !addendum.is_empty() {
        sources.insert("addendum", addendum.join(", "));
    }
    if skills_present {
        let paths: Vec<String> = skills
            .iter()
            .filter(|skill| !skill.disable_model_invocation)
            .map(|skill| skill.file_path.display().to_string())
            .collect();
        sources.insert(
            "skills",
            format!("texts/skills.md, {}", paths.join(", ")),
        );
    }
    sources
}

/// The `handoff_note` source: the asset that renders the note, then its path. `None` when no note
/// loads. The asset is `handoff_note_over.md` when the note's tokens exceed `handoff.maxTokens`.
pub fn handoff_note_label(setup: &Setup) -> Option<String> {
    let note = setup.handoff_note()?;
    let max_tokens = setup
        .loaded
        .settings
        .get::<frank_settings::handoff::HandoffSettings>()
        .max_tokens;
    let asset = if max_tokens > 0 && note.tokens > max_tokens {
        "texts/handoff_note_over.md"
    } else {
        "texts/handoff_note.md"
    };
    Some(format!("{asset}, {}", note.path.display()))
}

/// The `project_context` source: the two built-in prompt files, then each context file the plan
/// keeps. Mirrors `frank config show`, so the two commands name the same files.
fn project_context_label(setup: &Setup, texts: &PromptTexts) -> String {
    let plan = plan_context(
        &setup.context_files(),
        setup.loaded.settings.context_max_bytes,
        |files, marker| prompt::section_len(files, marker, texts),
    );
    let mut sources =
        vec!["texts/project_context.md, texts/project_instruction.md".to_owned()];
    sources.extend(
        plan.files
            .iter()
            .map(|file| file.path.display().to_string()),
    );
    sources.join(", ")
}

/// The label of a file in the root seat folder, as `frank prompt dump` names it: `None` when the
/// folder has no such file.
fn seat_file_label(setup: &Setup, name: &str) -> Option<String> {
    runtime::root_file_path(setup, name).map(|path| path.display().to_string())
}

/// The path of override file `name` that a run reads: the project's copy when the project is
/// trusted and has one, else the agent directory's.
fn override_label(setup: &Setup, name: &str) -> Option<String> {
    let project = setup
        .project_config()
        .map(|dir| dir.join(name))
        .filter(|path| path.exists());
    project
        .or_else(|| Some(setup.agent_dir.join(name)).filter(|path| path.exists()))
        .map(|path| path.display().to_string())
}
