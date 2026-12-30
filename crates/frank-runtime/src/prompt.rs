//! System prompt assembly. The prompt texts are read from the agent directory's `texts/` folder,
//! else the seed's, through `frank_loader::brief::shipped_text`, so an edit to a text takes effect
//! without a rebuild. The README and docs pages come from `frank-docs` through
//! `install_doc_source`. This module only chooses sections and fills their placeholders. The
//! prompt's inputs and the byte-budget plan live
//! in `frank_loader::prompt`, which measures a section through `section_len` here, so the asset text
//! has one owner.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

use anyhow::Context;
use frank_fmt::text::fill;
use frank_loader::brief::shipped_text;
use frank_loader::context::ContextFile;
use frank_loader::prompt::{CustomPrompt, PromptInput, Section, plan_context};
use frank_loader::rules;
use frank_loader::seed::{SHIPPED_DIR, TEXTS_DIR};
use frank_types::fnv1a_32;

use frank_session::session::entries::PromptBlockRecord;
use frank_session::session::handoff_note::HandoffNote;
use frank_settings::Settings;
use frank_settings::prompt::{PromptSettings, ToolsInventory};
use frank_settings::tools::WorkMode;

/// The override file a user puts in `.frank/` or the agent directory. Its text replaces the
/// preamble, tools and rules sections.
pub const SYSTEM_FILE: &str = "SYSTEM.md";
/// The template file a user puts in `.frank/` or the agent directory. Its text is rendered with
/// `frank_loader::template::render` and replaces the preamble; its tools and rules blocks follow it,
/// unless its rendered text already holds the tool list; `SYSTEM.md` wins when both files are present.
pub const SYSTEM_TEMPLATE_FILE: &str = "SYSTEM_TEMPLATE.md";
/// A lane's template: `roles/<seat>/SYSTEM_TEMPLATE.md` first, else this file in `.frank/` or the
/// agent directory. It renders like `SYSTEM_TEMPLATE.md`, with `{{seat}}` added, and replaces the
/// same sections of a lane's prompt. The root never reads it.
pub const SUBAGENT_TEMPLATE_FILE: &str = "SUBAGENT_TEMPLATE.md";
/// The directory, in `.frank/` or the agent directory, of the named lane templates a seat's
/// `template` header key picks: `templates/<name>.md`.
pub const TEMPLATES_DIR: &str = "templates";
/// The override file a user puts in `.frank/` or the agent directory. Its text is appended as the
/// addendum.
pub const APPEND_FILE: &str = "APPEND_SYSTEM.md";
/// The root chat's template, in the root seat folder: `<rolesDir>/root/system.md`. It renders exactly
/// as `SYSTEM_TEMPLATE_FILE` does and wins over it; `SYSTEM.md` still wins over both. It is not a
/// `ROLE_FILES` entry: the folder holds it for the root chat's preamble, not for
/// `frank prompt --agent root`.
pub const ROOT_SYSTEM_FILE: &str = "system.md";
/// The root chat's addendum, in the root seat folder: `<rolesDir>/root/append.md`. It wins over
/// `APPEND_FILE`, and no lane reads it: a lane's addendum is `APPEND_FILE` alone, so the root's own
/// text never reaches a child.
pub const ROOT_APPEND_FILE: &str = "append.md";

/// Sections in the order the model reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSections(pub Vec<Section>);

impl PromptSections {
    /// One record per section: its name, the 8-hex FNV-1a of its text as rendered (before any path
    /// tokens are written), and its byte length.
    pub fn blocks(&self) -> Vec<PromptBlockRecord> {
        self.0
            .iter()
            .map(|section| PromptBlockRecord {
                name: section.name.to_owned(),
                sha: format!("{:08x}", fnv1a_32(section.text.as_bytes())),
                bytes: section.text.len() as u64,
            })
            .collect()
    }

    pub fn render(&self) -> String {
        self.0
            .iter()
            .map(|section| section.text.as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// The machine paths a stored prompt must not carry: the working directory, the agent directory and
/// the home directory. A stored prompt names them by token, so a resume on another checkout expands
/// them back.
pub struct PromptRoots {
    pub cwd: String,
    pub agent_dir: String,
    pub home: String,
}

/// Each non-empty root with its token, longest root first, so a root that contains another is
/// replaced whole.
fn root_tokens(roots: &PromptRoots) -> Vec<(&str, &'static str)> {
    let mut pairs = vec![
        (roots.cwd.as_str(), "{cwd}"),
        (roots.agent_dir.as_str(), "{agent_dir}"),
        (roots.home.as_str(), "{home}"),
    ];
    pairs.retain(|(root, _)| !root.is_empty());
    pairs.sort_by_key(|(root, _)| std::cmp::Reverse(root.len()));
    pairs
}

/// `text` with each root replaced by its token and each literal `{` written `{{`. The stored text
/// must round-trip exactly through `from_tokens`, so text that already reads `{home}` stays literal.
/// A root is matched before the brace escape, so a root's own braces still become a token.
pub fn to_tokens(text: &str, roots: &PromptRoots) -> String {
    let roots = root_tokens(roots);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some((root, token)) = roots.iter().find(|(root, _)| rest.starts_with(root)) {
            out.push_str(token);
            rest = &rest[root.len()..];
        } else if c == '{' {
            out.push_str("{{");
            rest = &rest[1..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// `text` with each token replaced by its root and each `{{` by `{`: the reverse of `to_tokens`.
pub fn from_tokens(text: &str, roots: &PromptRoots) -> String {
    let roots = root_tokens(roots);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("{{") {
            out.push('{');
            rest = after;
        } else if let Some((root, token)) = roots.iter().find(|(_, token)| rest.starts_with(*token))
        {
            out.push_str(root);
            rest = &rest[token.len()..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// The key a stored prompt is valid under: 8-hex FNV-1a over the roots and the run's overrides.
/// A resume whose key differs builds fresh.
pub fn context_key(roots: &PromptRoots, overrides: &str) -> String {
    let joined = format!(
        "{}\0{}\0{}\0{}",
        roots.cwd, roots.agent_dir, roots.home, overrides
    );
    format!("{:08x}", fnv1a_32(joined.as_bytes()))
}

/// One prompt text the run reads from disk. file() is its name under texts/.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Text {
    Preamble,
    PreambleRoot,
    Tools,
    ToolsDevices,
    ToolsNone,
    WorkModeTools,
    WorkModeEval,
    WorkModeMeasure,
    Rules,
    ReplyLanguage,
    BashFileOps,
    Docs,
    ProjectContext,
    ProjectInstruction,
    Skills,
    SkillsLoadRead,
    SkillsLoadBash,
    SkillEntry,
    Playbooks,
    Delegation,
    HandoffNote,
    HandoffNoteOver,
    GoalRound,
    AskRound,
    AskRelated,
    PlanMode,
    PlanReview,
    PlaybookStopReminder,
    TodoStopReminder,
    TodoMissingReminder,
    TodoStartReminder,
    TodoCompactionNote,
    RunningCompactionNote,
    FinishCheck,
    MemoryGuidance,
    MemoryExtractSystem,
    MemoryExtractInput,
    ResultCheck,
    ResultCheckFix,
}

impl Text {
    pub const ALL: [Text; 39] = [
        Text::Preamble,
        Text::PreambleRoot,
        Text::Tools,
        Text::ToolsDevices,
        Text::ToolsNone,
        Text::WorkModeTools,
        Text::WorkModeEval,
        Text::WorkModeMeasure,
        Text::Rules,
        Text::ReplyLanguage,
        Text::BashFileOps,
        Text::Docs,
        Text::ProjectContext,
        Text::ProjectInstruction,
        Text::Skills,
        Text::SkillsLoadRead,
        Text::SkillsLoadBash,
        Text::SkillEntry,
        Text::Playbooks,
        Text::Delegation,
        Text::HandoffNote,
        Text::HandoffNoteOver,
        Text::GoalRound,
        Text::AskRound,
        Text::AskRelated,
        Text::PlanMode,
        Text::PlanReview,
        Text::PlaybookStopReminder,
        Text::TodoStopReminder,
        Text::TodoMissingReminder,
        Text::TodoStartReminder,
        Text::TodoCompactionNote,
        Text::RunningCompactionNote,
        Text::FinishCheck,
        Text::MemoryGuidance,
        Text::MemoryExtractSystem,
        Text::MemoryExtractInput,
        Text::ResultCheck,
        Text::ResultCheckFix,
    ];

    pub fn file(self) -> &'static str {
        match self {
            Text::Preamble => "preamble.md",
            Text::PreambleRoot => "preamble_root.md",
            Text::Tools => "tools.md",
            Text::ToolsDevices => "tools_devices.md",
            Text::ToolsNone => "tools_none.md",
            Text::WorkModeTools => "work_mode_tools.md",
            Text::WorkModeEval => "work_mode_eval.md",
            Text::WorkModeMeasure => "work_mode_measure.md",
            Text::Rules => "rules.md",
            Text::ReplyLanguage => "reply_language.md",
            Text::BashFileOps => "bash_file_ops.md",
            Text::Docs => "docs.md",
            Text::ProjectContext => "project_context.md",
            Text::ProjectInstruction => "project_instruction.md",
            Text::Skills => "skills.md",
            Text::SkillsLoadRead => "skills_load_read.md",
            Text::SkillsLoadBash => "skills_load_bash.md",
            Text::SkillEntry => "skill_entry.md",
            Text::Playbooks => "playbooks.md",
            Text::Delegation => "delegation.md",
            Text::HandoffNote => "handoff_note.md",
            Text::HandoffNoteOver => "handoff_note_over.md",
            Text::GoalRound => "goal_round.md",
            Text::AskRound => "ask_round.md",
            Text::AskRelated => "ask_related.md",
            Text::PlanMode => "plan_mode.md",
            Text::PlanReview => "plan_review.md",
            Text::PlaybookStopReminder => "playbook_stop_reminder.md",
            Text::TodoStopReminder => "todo_stop_reminder.md",
            Text::TodoMissingReminder => "todo_missing_reminder.md",
            Text::TodoStartReminder => "todo_start_reminder.md",
            Text::TodoCompactionNote => "todo_compaction_note.md",
            Text::RunningCompactionNote => "running_compaction_note.md",
            Text::FinishCheck => "finish_check.md",
            Text::MemoryGuidance => "memory_guidance.md",
            Text::MemoryExtractSystem => "memory_extract_system.md",
            Text::MemoryExtractInput => "memory_extract_input.md",
            Text::ResultCheck => "result_check.md",
            Text::ResultCheckFix => "result_check_fix.md",
        }
    }

    /// The working-style block a `tools.workMode` value puts in the prompt.
    pub fn work_mode(mode: WorkMode) -> Text {
        match mode {
            WorkMode::Tools => Text::WorkModeTools,
            WorkMode::Eval => Text::WorkModeEval,
            WorkMode::Measure => Text::WorkModeMeasure,
        }
    }
}

/// The prompt texts a run reads once at start, indexed by `Text as usize`. `custom` marks each text
/// whose agent-directory copy differs from the shipped record (`.shipped/texts/`, or the seed's text
/// when no record exists); a copy identical to the shipped text, as `frank init` writes it, is not custom.
pub struct PromptTexts {
    texts: Vec<String>,
    custom: Vec<bool>,
}

impl PromptTexts {
    /// Reads every Text through frank_loader::brief::shipped_text (agent dir first, then seed). An error names the file.
    pub fn load(agent_dir: &Path, seed: &Path) -> anyhow::Result<PromptTexts> {
        let (texts, custom) = Text::ALL
            .iter()
            .map(|text| {
                let agent_file = agent_dir.join(TEXTS_DIR).join(text.file());
                let record = agent_dir.join(SHIPPED_DIR).join(TEXTS_DIR).join(text.file());
                let seed_file = seed.join(TEXTS_DIR).join(text.file());
                let shipped = std::fs::read(&record)
                    .ok()
                    .filter(|bytes| !bytes.is_empty())
                    .or_else(|| std::fs::read(&seed_file).ok());
                let custom = agent_file.is_file()
                    && shipped.is_some_and(|shipped| {
                        std::fs::read(&agent_file).ok().as_deref() != Some(shipped.as_slice())
                    });
                shipped_text(agent_dir, seed, text.file())
                    .with_context(|| format!("prompt text {}", text.file()))
                    .map(|body| (body, custom))
            })
            .collect::<anyhow::Result<Vec<(String, bool)>>>()?
            .into_iter()
            .unzip();
        Ok(PromptTexts { texts, custom })
    }

    pub fn get(&self, text: Text) -> &str {
        &self.texts[text as usize]
    }

    /// True when the agent directory's copy of this text differs from the shipped record (or the seed's text when there is no record).
    pub fn is_custom(&self, text: Text) -> bool {
        self.custom[text as usize]
    }
}

/// The docs pages, installed once at startup by the binary from `frank-docs`, which holds
/// `README.md` and every `docs/**/*.md`: every page path, and the call that returns a
/// page's text when something first asks for it. It is the one list of pages: the index,
/// `promptDocs` and `docs://` all read it, so a new page needs no edit here.
struct DocSource {
    paths: &'static [&'static str],
    page: fn(&str) -> Option<&'static str>,
}

static DOC_SOURCE: OnceLock<DocSource> = OnceLock::new();

/// Installs the pages. The first call wins; a binary calls it once before any run starts.
pub fn install_doc_source(paths: &'static [&'static str], page: fn(&str) -> Option<&'static str>) {
    let _ = DOC_SOURCE.set(DocSource { paths, page });
}

/// A page's one-line summary: its row in `docs/index.md`'s page table, else its `# ` title.
pub(crate) fn doc_summary(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path);
    let row = doc_page("docs/index.md").and_then(|index| {
        index.lines().find_map(|line| {
            let rest = line.strip_prefix(&format!("| [{name}]({name}) | "))?;
            rest.split(" | ").next()
        })
    });
    row.or_else(|| {
        doc_page(path)?
            .lines()
            .find_map(|line| line.strip_prefix("# "))
    })
    .unwrap_or("")
}

/// The docs pages `names` selects, in path order, and every name no page answers to, in the
/// order it was given.
pub fn select_doc_pages(names: &[String]) -> (Vec<&'static str>, Vec<String>) {
    let pages = doc_paths()
        .filter(|path| names.iter().any(|name| name == path))
        .collect();
    let unknown = names
        .iter()
        .filter(|name| !doc_paths().any(|path| path == name.as_str()))
        .cloned()
        .collect();
    (pages, unknown)
}

/// The text of the page `path` names, for the `docs://` address scheme, so
/// `docs://docs/sessions.md` reads that page. `None` for a path no page has, and for every path
/// until a binary has called `install_doc_source`.
pub fn doc_page(path: &str) -> Option<&'static str> {
    (DOC_SOURCE.get()?.page)(path)
}

/// Every page path, in path order, as the index and the `docs://` scheme's error name them.
pub fn doc_paths() -> impl Iterator<Item = &'static str> {
    DOC_SOURCE
        .get()
        .map_or(&[][..], |source| source.paths)
        .iter()
        .copied()
}

/// The rules a seat receives: every always-apply rule in the pool first, in pool order, then the
/// rules its role names, in the order it lists them. A role's list adds advisory rules and never
/// drops an always-apply one, unless the role sets `always_rules = false`, which leaves only the
/// named rules. A replace-mode seat gets its named rules only, as before.
pub fn seat_rules(
    pool: Vec<rules::RuleFile>,
    selected: Option<&[String]>,
    persona: frank_loader::PersonaMode,
    always_rules: bool,
    diagnostics: &mut Vec<String>,
) -> Vec<rules::RuleFile> {
    let pool: Vec<rules::RuleFile> = pool.into_iter().filter(|rule| rule.lanes).collect();
    if matches!(persona, frank_loader::PersonaMode::Replace) {
        return rules::for_role(pool, selected, diagnostics);
    }
    let (mut kept, rest): (Vec<_>, Vec<_>) = if always_rules {
        pool.into_iter().partition(|rule| rule.always_apply)
    } else {
        (Vec::new(), pool)
    };
    let named: Option<Vec<String>> = selected.map(|names| {
        names
            .iter()
            .filter(|name| !kept.iter().any(|rule| &rule.name == *name))
            .cloned()
            .collect()
    });
    kept.extend(rules::for_role(rest, named.as_deref(), diagnostics));
    kept
}

/// Builds the prompt sections; `root` selects the root preamble, and `work_mode` is the optional
/// root working-style block, which a lane never carries: a lane's tool set is cut to its seat, so
/// guidance aimed at the root's tools would name tools the lane does not have.
pub fn build(
    input: &PromptInput<'_>,
    texts: &PromptTexts,
    tools: ToolsInventory,
    work_mode: Option<WorkMode>,
    root: bool,
) -> anyhow::Result<PromptSections> {
    let mut sections = Vec::new();

    match input
        .custom_prompt
        .filter(|custom| !custom.text().is_empty())
    {
        Some(custom) => {
            sections.push(Section {
                name: "preamble",
                text: custom.text().to_owned(),
            });
            // A literal replaces the tool list and the rules. A template keeps both, as the base
            // prompt has them, except that a template whose rendered text already lists the tools does not get a second list.
            match custom {
                CustomPrompt::Literal(_) => {}
                CustomPrompt::Template { places_tools, .. } => {
                    // The working-style block is about which tool to reach for, not the list, so a
                    // template that places the tools itself still carries it.
                    if let Some(mode) = work_mode {
                        sections.push(work_mode_section(texts, mode));
                    }
                    if !places_tools {
                        sections.push(tools_section(input, texts, tools));
                    }
                    sections.push(tagged("rules", rules(input, texts)));
                }
            }
        }
        None => {
            // The root chat gets its own preamble (`root` is true); a lane keeps the base one.
            let preamble = if root {
                Text::PreambleRoot
            } else {
                Text::Preamble
            };
            sections.push(Section {
                name: "preamble",
                text: template(texts.get(preamble)),
            });
            sections.push(tools_section(input, texts, tools));
            if let Some(mode) = work_mode {
                sections.push(work_mode_section(texts, mode));
            }
            sections.push(tagged("rules", rules(input, texts)));
            if input.delegates && input.selected_tools.contains(&"task") {
                let offered = |name: &str| input.offered_agents.iter().any(|agent| agent == name);
                // Each `{{#if agent:NAME}}` tag in the text names its flag; it is on when NAME is offered.
                let text = texts.get(Text::Delegation);
                // A custom override is the operator's literal text; only the shipped one has flags to render.
                let delegation = if texts.is_custom(Text::Delegation) {
                    text.to_owned()
                } else {
                    let flags: Vec<(&str, bool)> = text
                        .split("{{#if ")
                        .skip(1)
                        .filter_map(|rest| rest.split_once("}}").map(|(flag, _)| flag.trim()))
                        .filter_map(|flag| {
                            let name = flag.strip_prefix("agent")?.strip_prefix(':')?;
                            Some((flag, offered(name)))
                        })
                        .collect();
                    frank_loader::template::render(text, &[], &flags)
                        .map_err(|error| anyhow::anyhow!("rendering {}: {error}", Text::Delegation.file()))?
                };
                sections.push(tagged("delegation", template(&delegation)));
            }
        }
    }
    // A custom prompt replaces rules, so the language pin is its own section and stays.
    sections.push(tagged(
        "reply_language",
        template(texts.get(Text::ReplyLanguage)),
    ));
    // The docs addressing block is how an agent learns what Frank already does, so a custom preamble keeps it.
    if input.doc_pages.is_some() {
        sections.push(tagged("docs", docs(texts)));
    }
    // Always-apply rules render as an index; only `advisory_index` stub rules inline bodies.
    let always: Vec<rules::RuleFile> = input
        .rules
        .iter()
        .filter(|rule| rule.always_apply)
        .cloned()
        .collect();
    if !always.is_empty() {
        sections.push(tagged(
            "generic_rules",
            rules::advisory_index(&always, true),
        ));
    }
    let advisory: Vec<_> = input
        .rules
        .iter()
        .filter(|rule| !rule.always_apply)
        .cloned()
        .collect();
    if !advisory.is_empty() {
        // The `generic_rules` block already carries the heading when it is there.
        sections.push(tagged(
            "role_rules",
            rules::advisory_index(&advisory, always.is_empty()),
        ));
    }

    if let Some(addendum) = input.append_system_prompt.filter(|text| !text.is_empty()) {
        sections.push(tagged("addendum", addendum.to_owned()));
    }
    if let Some(skills) = skills_block(input, texts) {
        sections.push(tagged("skills", skills));
    }
    // Worktrees of one repo share `playbooks` and `project_context`, so both go in the shared system
    // block. `project_context` names files relative to the folder. `playbooks` lists directories,
    // which match when they are outside the worktree. On a row with a system identity the Anthropic
    // encoder starts the second system block at the first of `root_context`, `handoff_note`, the
    // memory guidance heading, `task_context` or `cwd` that follows `project_context`
    // (`folder_tail_start`). So those openings, and their place after the shared text, matter.
    if let Some(playbooks) = playbooks_block(input, texts) {
        sections.push(tagged("playbooks", playbooks));
    }
    // The blocks that change between runs come last, so an edit to one leaves the bytes before it
    // cached.
    // A file inside the working directory is named relative to it, so lanes in different
    // worktrees print the same block.
    let files: Vec<ContextFile> = input
        .context_files
        .iter()
        .map(|file| ContextFile {
            path: file
                .path
                .strip_prefix(input.cwd)
                .unwrap_or(&file.path)
                .to_path_buf(),
            content: file.content.clone(),
        })
        .collect();
    let context = plan_context(
        &files,
        input.context_max_bytes,
        |files, marker| section_len(files, marker, texts),
    );
    if !context.files.is_empty() || context.marker.is_some() {
        sections.push(tagged(
            "project_context",
            project_context(&context.files, context.marker.as_deref(), texts),
        ));
    }
    if let Some(memory) = input.memory.filter(|text| !text.is_empty()) {
        sections.push(Section {
            name: "memory",
            text: memory.to_owned(),
        });
    }
    sections.push(tagged(
        "cwd",
        input.cwd.to_string_lossy().replace('\\', "/"),
    ));

    Ok(PromptSections(sections))
}

/// The blocks `prompt.orchestration = false` drops, by section name.
pub const ORCHESTRATION_SECTIONS: &[&str] = &[
    "delegation",
    "role_rules",
    "generic_rules",
    "playbooks",
    "memory",
    "plan",
    "subagent_depth",
];

/// Drops the orchestration sections when `prompt.orchestration` is off, the `skills` section when `prompt.skills` is off, and the `tools` section when `prompt.toolsInventory` is `omit`. A run with the defaults keeps every section.
pub fn drop_disabled_sections(sections: &mut PromptSections, settings: &Settings) {
    let prompt = settings.get::<PromptSettings>();
    if !prompt.orchestration {
        sections.0.retain(|section| !ORCHESTRATION_SECTIONS.contains(&section.name));
    }
    if !prompt.skills {
        sections.0.retain(|section| section.name != "skills");
    }
    if prompt.tools_inventory == ToolsInventory::Omit {
        sections.0.retain(|section| section.name != "tools");
    }
}

/// The `tools` block: the tool list under the `tools.md` heading.
fn tools_section(input: &PromptInput<'_>, texts: &PromptTexts, style: ToolsInventory) -> Section {
    tagged(
        "tools",
        fill(
            &template(texts.get(Text::Tools)),
            &[("tools", &tools_list(input, texts, style))],
        ),
    )
}

/// The `work_mode` block: the working-style text `tools.workMode` picks.
fn work_mode_section(texts: &PromptTexts, mode: WorkMode) -> Section {
    tagged("work_mode", template(texts.get(Text::work_mode(mode))))
}

/// The `tools` block's list for this run's selected tools, as `inventory` renders it.
fn tools_list(input: &PromptInput<'_>, texts: &PromptTexts, style: ToolsInventory) -> String {
    inventory(
        input.selected_tools,
        input.tool_snippets,
        input.device_tools,
        texts,
        style,
    )
}

/// The `tools` block's body, and the `{{tools}}` value a template may use. `compact` gives the device
/// names, comma separated, since the request already names every tool it sends a schema for; `full`
/// gives one `- <name>: <purpose>` line per selected tool that has a purpose (`- <name> (device):
/// <purpose>` for a device). Both end with the paragraph that says how a device is called. When no
/// selected tool has a purpose, the body is `tools_none.md`'s text.
/// `tools::prompt_tools` gives every tool a purpose: its snippet, else the first line of its description.
pub fn inventory(
    selected: &[&str],
    snippets: &HashMap<&str, &str>,
    devices: &[&str],
    texts: &PromptTexts,
    style: ToolsInventory,
) -> String {
    // `omit` gives an empty list: the `tools` section is dropped, and a template's `{{tools}}` is empty.
    if style == ToolsInventory::Omit {
        return String::new();
    }
    let listed: Vec<(&str, &str, bool)> = selected
        .iter()
        .copied()
        .filter_map(|name| {
            let snippet = snippets.get(name).filter(|snippet| !snippet.is_empty())?;
            Some((name, *snippet, devices.contains(&name)))
        })
        .collect();
    if listed.is_empty() {
        return template(texts.get(Text::ToolsNone));
    }
    let mut text = if style == ToolsInventory::Compact {
        listed
            .iter()
            .filter_map(|&(name, _, device)| device.then_some(name))
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        listed
            .iter()
            .map(|&(name, snippet, device)| {
                let mark = if device { " (device)" } else { "" };
                format!("- {name}{mark}: {snippet}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    // The device paragraph says how a device is called. Every style keeps it: a device can be mounted
    // after the prompt is built (`append_device_lines`), and it would otherwise have no explanation.
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(&template(texts.get(Text::ToolsDevices)));
    text.trim_end().to_owned()
}

/// Adds the device lines the agent build mounted after the prompt was assembled, so an extension
/// tool named in `tools.lazy` is listed like the built-in devices: by its line in a `full` list, by
/// its name in the comma list of a `compact` one. A run without those lines
/// (a SYSTEM override that replaced the tools section) still lists the devices through
/// `read fr://`; the lines are left out there.
pub fn append_device_lines(sections: &mut PromptSections, lines: &[String], texts: &PromptTexts) {
    if lines.is_empty() {
        return;
    }
    let Some(section) = sections
        .0
        .iter_mut()
        .find(|section| section.name == "tools")
    else {
        return;
    };
    let how_to = template(texts.get(Text::ToolsDevices));
    let how_to = how_to.trim_end();
    let Some(at) = section.text.find(how_to) else {
        let none = template(texts.get(Text::ToolsNone));
        match section.text.find(&none) {
            Some(at) => section.text.replace_range(
                at..at + none.len(),
                &format!("{}\n\n{how_to}", lines.join("\n")),
            ),
            None => {
                section.text.push_str("\n\n");
                section.text.push_str(&lines.join("\n"));
            }
        }
        return;
    };
    let before = &section.text[..at];
    let listing = before
        .strip_prefix("<tools>\n")
        .unwrap_or(before)
        .trim_end();
    // Only a `full` list has `- ` lines; a `compact` one is the comma list of names, or nothing.
    if listing.lines().any(|line| line.starts_with("- ")) {
        section
            .text
            .insert_str(at, &format!("{}\n", lines.join("\n")));
        return;
    }
    let names = lines
        .iter()
        .filter_map(|line| line.strip_prefix("- ")?.split_once(" (device)"))
        .map(|(name, _)| name)
        .collect::<Vec<_>>()
        .join(", ");
    let has_list = listing.lines().next_back().is_some_and(|line| {
        line.split(", ")
            .all(|name| !name.is_empty() && !name.contains(' '))
    });
    if has_list {
        let end = before.trim_end().len();
        section.text.insert_str(end, &format!(", {names}"));
    } else {
        section.text.insert_str(at, &format!("{names}\n\n"));
    }
}

/// The bash file-operations rule when bash is the only way to list, search and find files, then
/// the prompt guidelines, then `rules.md`. A rule is trimmed, and an empty or repeated rule is
/// dropped, as pi's buildRules does. A tool's own guidelines are not repeated here: the request
/// already carries that tool's schema.
fn rules(input: &PromptInput<'_>, texts: &PromptTexts) -> String {
    let has = |name: &str| input.selected_tools.contains(&name);
    let file_operations = if has("bash") && !has("grep") && !has("find") && !has("ls") {
        Some(template(texts.get(Text::BashFileOps)))
    } else {
        None
    };
    let rules_md = template(texts.get(Text::Rules));
    let mut seen = HashSet::new();
    let lines: Vec<String> = file_operations
        .as_deref()
        .into_iter()
        .chain(input.prompt_guidelines.iter().copied())
        .chain(rules_md.lines())
        .map(str::trim)
        .filter(|rule| !rule.is_empty() && seen.insert(*rule))
        .map(|rule| format!("- {rule}"))
        .collect();
    lines.join("\n")
}

/// The `<docs>` body: the template's intro and routing prose. The pages stay embedded in the
/// binary and are read with `docs://<path>` when a task needs one, so the prompt carries the
/// addressing line and not the page list.
fn docs(texts: &PromptTexts) -> String {
    // Old agent-dir overrides still carry {all}/{pages}; fill them with the addressing line so a
    // stale override renders the new behaviour instead of a literal placeholder.
    fill(
        &template(texts.get(Text::Docs)),
        &[
            ("all", "read with `docs://<path>`; bare `docs://` names every page."),
            ("pages", ""),
        ],
    )
}

/// The rendered `project_context` section's byte length: the measurement `plan_context` takes as its
/// `measure` argument. The section text and the templates it fills live here, so asset text has one
/// owner and the loader's budget never renders a section itself.
pub fn section_len(files: &[ContextFile], marker: Option<&str>, texts: &PromptTexts) -> usize {
    tagged("project_context", project_context(files, marker, texts))
        .text
        .len()
}

fn project_context(files: &[ContextFile], marker: Option<&str>, texts: &PromptTexts) -> String {
    let instruction = template(texts.get(Text::ProjectInstruction));
    let mut parts = vec![template(texts.get(Text::ProjectContext))];
    parts.extend(files.iter().map(|file| {
        fill(
            &instruction,
            &[
                ("path", &file.path.display().to_string()),
                ("content", &file.content),
            ],
        )
    }));
    parts.extend(marker.map(str::to_owned));
    parts.join("\n\n")
}

/// The `<skills>` block: a load line for the first selected `read` or `bash` tool, then one line
/// per skill the model may invoke. `None` when no skill is visible or neither tool is selected.
fn skills_block(input: &PromptInput<'_>, texts: &PromptTexts) -> Option<String> {
    let read_selected = input.selected_tools.contains(&"read");
    if !read_selected && !input.selected_tools.contains(&"bash") {
        return None;
    }
    // `skill://` is a read address. Bash has no scheme table, so that seat turns a name into a
    // file through the directory the skill lives in.
    let refs = if read_selected {
        "When a skill file references a relative path, read that reference as `skill://name/rel`."
    } else {
        "When a skill file references a relative path, resolve it against that skill's directory."
    };
    let listed: Vec<&frank_loader::skills::Skill> = input
        .skills
        .iter()
        .filter(|skill| !skill.disable_model_invocation)
        .collect();
    if listed.is_empty() {
        return None;
    }
    let load = if read_selected {
        template(texts.get(Text::SkillsLoadRead))
    } else {
        fill(
            &template(texts.get(Text::SkillsLoadBash)),
            &[("roots", &skill_roots(&listed))],
        )
    };
    let entry = template(texts.get(Text::SkillEntry));
    let entries: Vec<String> = listed
        .iter()
        .map(|skill| {
            let address = if read_selected {
                format!("skill://{}", skill.name)
            } else {
                skill.file_path.display().to_string()
            };
            fill(
                &entry,
                &[
                    ("name", &skill.name),
                    (
                        "description",
                        &preview_description(&skill.description, input.skill_description_chars),
                    ),
                    ("address", &address),
                ],
            )
        })
        .collect();
    Some(fill(
        &template(texts.get(Text::Skills)),
        &[
            ("load", &load),
            ("refs", refs),
            ("skills", &entries.join("\n")),
        ],
    ))
}

/// The one-line description the skills index prints: one line of text, cut at `max_chars`. A long
/// description ends at a sentence end when one falls late enough to keep a routing hint, else at a
/// word end, as the reference's `previewSkillDescription` cuts it (`extensibility/skill-descriptions.ts`).
fn preview_description(text: &str, max_chars: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 || one_line.chars().count() <= max_chars {
        return one_line;
    }
    // The cut leaves room for the ellipsis, as the reference does.
    let boundary: String = one_line.chars().take(max_chars - 1).collect();
    let sentence = boundary
        .rfind(['.', '!', '?'])
        .map(|at| boundary[..=at].to_owned())
        .filter(|sentence| sentence.chars().count() >= 40);
    if let Some(sentence) = sentence {
        return sentence;
    }
    let word = boundary
        .rfind(' ')
        .map(|at| boundary[..at].trim_end())
        .filter(|word| !word.is_empty())
        .unwrap_or(&boundary);
    format!("{word}…")
}

/// The directories the listed skills' files live under, unique and in listing order: `skill://` is
/// the read seat's address, so the bash seat gets the pattern that turns a name into a file.
fn skill_roots(skills: &[&frank_loader::skills::Skill]) -> String {
    let mut roots: Vec<String> = Vec::new();
    for skill in skills {
        if let Some(root) = skill.base_dir.parent() {
            let root = root.display().to_string();
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    roots.join(", ")
}

/// The `<playbooks>` block: the directories the loaded playbooks live in, not their bodies or
/// a per-file index; a playbook's text is read by its path in one of those directories. `None`
/// when no playbook is loaded or neither `read` nor `bash` is selected.
fn playbooks_block(input: &PromptInput<'_>, texts: &PromptTexts) -> Option<String> {
    if input.playbook_files.is_empty()
        || !(input.selected_tools.contains(&"read") || input.selected_tools.contains(&"bash"))
    {
        return None;
    }
    let mut dirs: Vec<String> = Vec::new();
    for file in input.playbook_files {
        if let Some(dir) = file.parent() {
            let dir = dir.display().to_string();
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs.sort();
    let lines: Vec<String> = dirs.iter().map(|dir| format!("- {dir}")).collect();
    // Old overrides carry {playbooks}; fill it with the directory lines too.
    Some(fill(
        &template(texts.get(Text::Playbooks)),
        &[("dirs", &lines.join("\n")), ("playbooks", &lines.join("\n"))],
    ))
}

/// A child's role block and the task's shared `§ Context`, as `child::role_text` builds them.
pub struct RoleText<'a> {
    /// The role block and the seat's autoloaded skill bodies. A replace-mode seat's context is in
    /// here too, since its prompt is this text as it stands.
    pub role: Cow<'a, str>,
    /// The `§ Context` block, which differs from one `task` call to the next.
    pub context: Option<String>,
}

impl<'a> From<&'a str> for RoleText<'a> {
    fn from(role: &'a str) -> Self {
        Self {
            role: Cow::Borrowed(role),
            context: None,
        }
    }
}

impl<'a> From<&'a String> for RoleText<'a> {
    fn from(role: &'a String) -> Self {
        Self::from(role.as_str())
    }
}

/// Puts a child's role block first, before the preamble, the tools and the shared rules: a seat
/// follows its own role before the scaffold every run shares, and the kickoff then names the worker
/// conventions after it. All of a seat's own text reads in one place. The context goes in its own
/// `task_context` block just before `cwd`, after everything the lanes of a seat share. An empty role
/// with no context leaves `sections` as they are.
pub fn insert_role(sections: &mut PromptSections, role: RoleText<'_>) {
    if let Some(context) = role.context {
        let at = sections
            .0
            .iter()
            .position(|section| section.name == "cwd")
            .unwrap_or(sections.0.len());
        sections.0.insert(at, tagged("task_context", context));
    }
    let role = role.role.trim();
    if role.is_empty() {
        return;
    }
    sections.0.insert(0, tagged("role", role.to_owned()));
}

/// Puts the `handoff_note` block after `project_context`, else before `memory` or `cwd`. Its body is
/// `handoff_note.md` filled with the note's path, tokens and content, or `handoff_note_over.md`
/// (no content) when the note's tokens exceed `max_tokens`. A `max_tokens` of 0 has no limit.
pub fn insert_handoff(
    sections: &mut PromptSections,
    note: &HandoffNote,
    max_tokens: u64,
    texts: &PromptTexts,
) {
    let path = note.path.display().to_string();
    let tokens = note.tokens.to_string();
    let body = if max_tokens > 0 && note.tokens > max_tokens {
        fill(
            &template(texts.get(Text::HandoffNoteOver)),
            &[("path", &path), ("tokens", &tokens)],
        )
    } else {
        fill(
            &template(texts.get(Text::HandoffNote)),
            &[
                ("path", &path),
                ("tokens", &tokens),
                ("content", &note.content),
            ],
        )
    };
    let at = handoff_position(sections);
    sections.0.insert(at, tagged("handoff_note", body));
}

/// Puts the `root_context` block, the packet `daemon/root-context.md` holds, at the handoff note's
/// place: after `project_context`, else before `memory` or `cwd`.
pub fn insert_root_context(sections: &mut PromptSections, packet: &str) {
    let at = handoff_position(sections);
    sections.0.insert(at, tagged("root_context", packet.trim_end().to_owned()));
}

/// Where the `handoff_note` block goes: after `project_context`, else before `memory` or `cwd`.
fn handoff_position(sections: &PromptSections) -> usize {
    sections
        .0
        .iter()
        .position(|section| section.name == "project_context")
        .map_or_else(
            || {
                sections
                    .0
                    .iter()
                    .position(|section| matches!(section.name, "memory" | "cwd"))
                    .unwrap_or(sections.0.len())
            },
            |at| at + 1,
        )
}

/// Gives a rebuilt prompt the `handoff_note` block the session already runs with, or none when it
/// had none. A rebuild reads the handoff directory again, so without this a session would embed its
/// own note, or another session's note that landed later, on every compaction.
pub fn keep_handoff(sections: &mut PromptSections, previous: &PromptSections) {
    if previous.0.is_empty() {
        return;
    }
    let kept = previous
        .0
        .iter()
        .find(|section| section.name == "handoff_note")
        .cloned()
        .or_else(|| stored_handoff(previous));
    sections.0.retain(|section| section.name != "handoff_note");
    if let Some(section) = kept {
        let at = handoff_position(sections);
        sections.0.insert(at, section);
    }
}

/// The `handoff_note` block inside a prompt stored as one text, such as a resumed session's
/// `frozen` section: the stored text keeps the block's tags, so the block is cut back out by them.
fn stored_handoff(previous: &PromptSections) -> Option<Section> {
    const OPEN: &str = "<handoff_note>\n";
    const CLOSE: &str = "\n</handoff_note>";
    let text = previous.render();
    let start = text.find(OPEN)?;
    let end = start + text[start..].find(CLOSE)? + CLOSE.len();
    Some(Section {
        name: "handoff_note",
        text: text[start..end].to_owned(),
    })
}

fn tagged(name: &'static str, body: String) -> Section {
    Section {
        name,
        text: format!("<{name}>\n{body}\n</{name}>"),
    }
}

/// The prompt text without its trailing newline.
fn template(text: &str) -> String {
    text.trim_end().to_owned()
}

