//! Find every role folder the search roots supply: a flat `agents/*.md` file and `roles/<role>/`
//! under the agent directory and a trusted project's config directory. The shipped seats are not
//! here: `frank-loader::seed` copies them into the agent directory.
//!
//! The roots are nearest first, `<cwd>/.frank/` then the agent directory, the order
//! `frank_config::asset_roots` uses in old Frank. A role folder wins over a flat file of the
//! same name, and having both is one diagnostic that names both paths. The flat `agents/*.md` reader
//! is the import path a role folder replaces; it keeps working so an existing seat tree loads.
//!
//! A role whose `role.toml` names `extends = "<base>"` folds onto the nearest folder of that name,
//! in any root: [`fold_extends`] does the walk, cycle and depth checks, and [`inherit`] the merge.
//! Such a folder may hold only TOML files: with no `agent.md` it takes its base's.
//!
//! The roles come back in ascending precedence, so a caller that overwrites by name keeps the one from the nearest root.
//!
//! The retired orchestrator seats ([`RETIRED_SEATS`]) never load: a folder or flat file still on
//! disk under one of those names is skipped with one diagnostic, whatever its bytes. The files
//! themselves are left untouched: [`crate::seed::refresh_shipped`] never deletes them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use frank_types::ThinkingLevel;

use crate::files::{self, RoleTexts};
use crate::role::{RoleDir, RoleSpec};
use crate::seat::{AgentFile, SeatSource, SkippedSeat};

/// The orchestrator seats renamed to `lead` on 2026-12-11 (decision 2026-12-11 orchestrator-seats).
/// The compat seats `poteto-agent`, `Frank unit` and `owner` retired on 2026-12-21; `frank` replaces them.
/// Kept folders and flat files under these names never load as seats; `deep` is not one of them, so
/// the sidebar's `modelRoles` alias keeps working.
pub const RETIRED_SEATS: [&str; 6] = [
    "frank-deep",
    "poteto-agent-deep",
    "track-lead",
    "poteto-agent",
    "pot",
    "owner",
];

/// The seat a retired name is replaced by in its diagnostic: `frank` for the 2026-12-21 names.
fn retired_replacement(name: &str) -> &'static str {
    match name {
        "poteto-agent" | "pot" | "owner" => "frank",
        _ => "lead",
    }
}

/// The words that mark a retired-seat notice, between the path it names and the seat.
const RETIRED_NOTICE: &str = ": retired seat ";

/// The notice in a printed `line`, without its `frank: warning: ` prefix, when the line is the
/// diagnostic for a [`RETIRED_SEATS`] name. A printer keys on it to print each folder's notice once.
pub fn retired_notice(line: &str) -> Option<&str> {
    let notice = line.strip_prefix("frank: warning: ").unwrap_or(line);
    notice.contains(RETIRED_NOTICE).then_some(notice)
}

/// The diagnostic for a folder or flat file under a retired name, at `path`.
fn retired_diagnostic(path: &str, name: &str) -> String {
    format!(
        "{path}{RETIRED_NOTICE}{name:?} ignored; use {}",
        retired_replacement(name)
    )
}

/// The directories a seat is read from. `project` is a trusted project's config directory;
/// `untrusted_project` is the same directory when the project is not trusted, so the reader can
/// name the path it skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRoots {
    pub agent_dir: PathBuf,
    pub project: Option<PathBuf>,
    pub untrusted_project: Option<PathBuf>,
    /// The `roles/` directory name, from the `rolesDir` setting.
    pub roles: String,
    /// The flat `agents/` directory name, from the `app.toml` `agentsDirName` key.
    pub agents: String,
    /// The most `extends` links a seat's chain may hold. The caller sets it from its settings.
    pub max_extends_depth: usize,
}

/// Which file supplied one layer of a role: `path` is `None` when the file is absent, so a manifest
/// column can show the layer as unset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileProvenance {
    pub file: &'static str,
    pub path: Option<PathBuf>,
}

/// Where each layer of one role came from: the files themselves, and for every spec field, the
/// file that supplied the value that won.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sources {
    pub files: Vec<FileProvenance>,
    /// Field name to the file that set it: `"role.toml"`, `"tools.toml"`, `"skills.toml"` or
    /// `"agent.md"`. A field no layer set has no entry.
    pub fields: BTreeMap<&'static str, &'static str>,
    /// Field name to the path of the file that set it. A folded role keeps the base's path for a
    /// field only the base set.
    pub field_paths: BTreeMap<&'static str, PathBuf>,
}

impl Sources {
    /// The path that supplied `file`, when it exists.
    pub fn path(&self, file: &str) -> Option<&Path> {
        self.files
            .iter()
            .find(|entry| entry.file == file)
            .and_then(|entry| entry.path.as_deref())
    }

    /// The file that supplied `field`, when a layer set it.
    pub fn field(&self, field: &str) -> Option<&'static str> {
        self.fields.get(field).copied()
    }

    /// The path of the file that supplied `field`, when a layer set it.
    pub fn field_path(&self, field: &str) -> Option<&Path> {
        self.field_paths.get(field).map(PathBuf::as_path)
    }

    fn from_dir(dir: &Path) -> Self {
        Sources {
            files: files::ROLE_FILES
                .iter()
                .map(|file| {
                    let path = dir.join(file);
                    FileProvenance {
                        file,
                        path: path.is_file().then_some(path),
                    }
                })
                .collect(),
            fields: BTreeMap::new(),
            field_paths: BTreeMap::new(),
        }
    }
}

/// Which file set each spec field: `agent.md` for the fields its header carries, then the four TOML
/// files, which are the later layer and win a field they set. A field no layer set is left out.
fn attribute(agent: &RoleSpec, dir: &RoleDir) -> BTreeMap<&'static str, &'static str> {
    const HEAD: &str = "agent.md";
    const ROLE: &str = "role.toml";
    const TOOLS: &str = "tools.toml";
    const SKILLS: &str = "skills.toml";
    let mut fields = BTreeMap::new();
    let mut set = |name: &'static str, from: &'static str| {
        fields.insert(name, from);
    };
    if agent.model.is_some() {
        set("model", HEAD);
    }
    if agent.tools_allow.is_some() {
        set("tools_allow", HEAD);
    }
    if agent.skills_autoload.is_some() {
        set("skills_autoload", HEAD);
    }
    if !agent.prompt_fragments.is_empty() {
        set("prompt_fragments", HEAD);
    }
    if agent.max_tool_calls.is_some() {
        set("max_tool_calls", HEAD);
    }
    if agent.wall_secs.is_some() {
        set("wall_secs", HEAD);
    }
    if dir.role.model.is_some() {
        set("model", ROLE);
    }
    if dir.role.reasoning.is_some() {
        set("reasoning", ROLE);
    }
    if dir.role.fallback_chain.is_some() {
        set("fallback_chain", ROLE);
    }
    if dir.role.tier.is_some() {
        set("tier", ROLE);
    }
    if dir.role.width_floor.is_some() {
        set("width_floor", ROLE);
    }
    if dir.role.max_tool_calls.is_some() {
        set("max_tool_calls", ROLE);
    }
    if dir.role.wall_secs.is_some() {
        set("wall_secs", ROLE);
    }
    if dir.role.requests.is_some() {
        set("requests", ROLE);
    }
    if dir.role.sandbox_mode.is_some() {
        set("sandbox_mode", ROLE);
    }
    if dir.role.permission_mode.is_some() {
        set("permission_mode", ROLE);
    }
    if dir.role.approval.is_some() {
        set("approval", ROLE);
    }
    if dir.role.playbook.is_some() {
        set("playbook", ROLE);
    }
    if dir.role.model_defaults.is_some() {
        set("model_defaults", ROLE);
    }
    if dir.role.theme.is_some() {
        set("theme", ROLE);
    }
    if dir.role.kernel.is_some() {
        set("kernel", ROLE);
    }
    if dir.role.deliverable.is_some() {
        set("deliverable", ROLE);
    }
    if dir.role.context.is_some() {
        set("context", ROLE);
    }
    if dir.role.rules.is_some() {
        set("rules", ROLE);
    }
    if dir.role.always_rules.is_some() {
        set("always_rules", ROLE);
    }
    if dir.role.hooks.is_some() {
        set("hooks", ROLE);
    }
    if !dir.role.fragments.is_empty() {
        set("prompt_fragments", ROLE);
    }
    if dir.tools.allow.is_some() {
        set("tools_allow", TOOLS);
    }
    if dir.tools.deny.is_some() {
        set("tools_deny", TOOLS);
    }
    if dir.skills.autoload.is_some() {
        set("skills_autoload", SKILLS);
    }
    if dir.skills.catalog.is_some() {
        set("skills_catalog", SKILLS);
    }
    fields
}

/// One role as its layers left it: the name the folder has, the `agent.md` fields, the folded spec
/// and where each file came from.
#[derive(Debug, Clone, PartialEq)]
pub struct RoleFolder {
    pub name: String,
    pub source: SeatSource,
    /// The role folder, or the flat `agents/*.md` file.
    pub dir: PathBuf,
    pub agent: AgentFile,
    pub spec: RoleSpec,
    pub sources: Sources,
    /// The base seat `role.toml` names. Set until [`fold_extends`] folds the role onto it.
    pub extends: Option<String>,
    /// Whether the folder holds its own `agent.md`. Without one, `agent` is empty until the fold
    /// gives the role its base's.
    pub own_agent: bool,
    /// The level the base resolves to (see `seat::thinking_level_of`), kept apart from `agent` so a
    /// folder's own level stays its own. A folder that sets no level of its own takes it.
    pub inherited_thinking_level: Option<ThinkingLevel>,
}

impl RoleFolder {
    /// The path a diagnostic names for this role.
    pub fn label(&self) -> String {
        self.dir.display().to_string()
    }
}

/// Every role the roots hold, in ascending precedence, so a caller that overwrites by name keeps
/// the nearest one. A role folder that cannot be read is an `Err` under its name, in its place in
/// that order, so [`fold_extends`] hides the farther roles of that name. Diagnostics are appended
/// for each name declared twice under one root, and each project folder skipped because the project
/// is untrusted.
pub fn scan(
    roots: &RoleRoots,
    diagnostics: &mut Vec<String>,
) -> Vec<Result<RoleFolder, SkippedSeat>> {
    scan_with(roots, &[], diagnostics)
}

/// `scan` plus the roles an extension or a Claude plugin supplies from `extra`, one directory
/// each. They come before the agent directory's, so a user's own role of the same name wins.
pub fn scan_with(
    roots: &RoleRoots,
    extra: &[PathBuf],
    diagnostics: &mut Vec<String>,
) -> Vec<Result<RoleFolder, SkippedSeat>> {
    let mut out = scan_extra(extra, SeatSource::Extension, diagnostics);
    out.extend(root_roles(
        &roots.agent_dir,
        roots,
        SeatSource::User,
        diagnostics,
    ));
    match roots.project.as_deref() {
        Some(project) => out.extend(root_roles(project, roots, SeatSource::Project, diagnostics)),
        None => {
            if let Some(untrusted) = roots.untrusted_project.as_deref() {
                note_untrusted(untrusted, roots, diagnostics);
            }
        }
    }
    out
}

/// Every role one directory supplies: a `<name>/agent.md` role folder or a flat `<name>.md` agent
/// file directly under it. This is the shape an extension's `agents` root and a Claude plugin's
/// `agents/` folder both have. Each directory is read in path order.
pub fn scan_extra(
    dirs: &[PathBuf],
    source: SeatSource,
    diagnostics: &mut Vec<String>,
) -> Vec<Result<RoleFolder, SkippedSeat>> {
    let mut out: Vec<Result<RoleFolder, SkippedSeat>> = Vec::new();
    for dir in dirs {
        out.extend(flat_from_dir(dir, source, diagnostics).into_iter().map(Ok));
        out.extend(folders_from_dir(dir, source, diagnostics));
    }
    out
}

/// One root's flat `agents/*.md` files, then its `roles/<role>/` folders, each sorted by path so
/// the folder of a name lands after the flat file it replaces.
fn root_roles(
    base: &Path,
    roots: &RoleRoots,
    source: SeatSource,
    diagnostics: &mut Vec<String>,
) -> Vec<Result<RoleFolder, SkippedSeat>> {
    let flat = flat_roles(base, roots, source, diagnostics);
    let folders = folder_roles(base, roots, source, diagnostics);
    for (index, first) in flat.iter().enumerate() {
        for second in &flat[index + 1..] {
            if first.name == second.name {
                diagnostics.push(format!(
                    "role {:?}: flat agent files {} and {} both name it; declare it once",
                    first.name,
                    first.label(),
                    second.label(),
                ));
            }
        }
    }
    for folder in folders.iter().flatten() {
        let Some(flat) = flat.iter().find(|role| role.name == folder.name) else {
            continue;
        };
        diagnostics.push(format!(
            "role {:?}: role folder {} and flat agent file {} both exist; the folder wins",
            folder.name,
            folder.label(),
            flat.label(),
        ));
    }
    let mut out: Vec<Result<RoleFolder, SkippedSeat>> = flat.into_iter().map(Ok).collect();
    out.extend(folders);
    out
}

/// Every `*.md` file under `<base>/<agents>`, parsed into a role folder holding only `agent.md`.
fn flat_roles(
    base: &Path,
    roots: &RoleRoots,
    source: SeatSource,
    diagnostics: &mut Vec<String>,
) -> Vec<RoleFolder> {
    flat_from_dir(&base.join(&roots.agents), source, diagnostics)
}

/// Every `*.md` file directly under `dir`, parsed into a role folder holding only `agent.md`. A
/// missing directory is no roles and no diagnostic.
fn flat_from_dir(dir: &Path, source: SeatSource, diagnostics: &mut Vec<String>) -> Vec<RoleFolder> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            diagnostics.push(format!("read agents dir {}: {error}", dir.display()));
            return Vec::new();
        }
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "md") && path.is_file())
        .collect();
    paths.sort();
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let label = path.display().to_string();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                diagnostics.push(format!("{label}: {error}"));
                continue;
            }
        };
        match crate::seat::parse_agent(&text, &label, diagnostics) {
            Ok(agent) if RETIRED_SEATS.contains(&agent.name.as_str()) => {
                diagnostics.push(retired_diagnostic(&label, &agent.name));
            }
            Ok(agent) => {
                let spec = agent.spec();
                let fields = attribute(&spec, &RoleDir::default());
                let field_paths = fields.keys().map(|field| (*field, path.clone())).collect();
                let files = vec![FileProvenance {
                    file: "agent.md",
                    path: Some(path.clone()),
                }];
                out.push(RoleFolder {
                    name: agent.name.clone(),
                    source,
                    dir: path,
                    sources: Sources {
                        files,
                        fields,
                        field_paths,
                    },
                    spec,
                    agent,
                    extends: None,
                    own_agent: true,
                    inherited_thinking_level: None,
                });
            }
            Err(error) => diagnostics.push(error),
        }
    }
    out
}

/// Every `roles/<role>/` folder under `<base>/<roles>`, sorted by path.
fn folder_roles(
    base: &Path,
    roots: &RoleRoots,
    source: SeatSource,
    diagnostics: &mut Vec<String>,
) -> Vec<Result<RoleFolder, SkippedSeat>> {
    folders_from_dir(&base.join(&roots.roles), source, diagnostics)
}

/// Every role folder directly under `dir`: a child directory holding `agent.md` or `role.toml`,
/// sorted by path. A folder with neither `agent.md` nor an `extends` is no role. A folder that
/// cannot be read is an `Err` under its name. A missing directory is no roles and no diagnostic.
fn folders_from_dir(
    dir: &Path,
    source: SeatSource,
    diagnostics: &mut Vec<String>,
) -> Vec<Result<RoleFolder, SkippedSeat>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            diagnostics.push(format!("read roles dir {}: {error}", dir.display()));
            return Vec::new();
        }
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();
    let mut out = Vec::with_capacity(paths.len());
    for dir in paths {
        let Some(name) = dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        if RETIRED_SEATS.contains(&name.as_str()) {
            diagnostics.push(retired_diagnostic(&dir.display().to_string(), &name));
            continue;
        }
        let folder = match is_role_folder(&dir) {
            Ok(false) => continue,
            Ok(true) => {
                let own_agent = dir.join("agent.md").is_file();
                match files::read(&dir) {
                    Ok(texts) => {
                        read_folder(name.clone(), dir, source, texts, own_agent, diagnostics)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        match folder {
            Ok(Some(folder)) => out.push(Ok(folder)),
            Ok(None) => {}
            Err(reason) => out.push(Err(SkippedSeat { name, reason })),
        }
    }
    out
}

/// Whether `dir` is a role folder: a directory holding an `agent.md` or a `role.toml`. A missing
/// path is no role. Any other stat error is an `Err` with its reason: `Path::is_file` reads that
/// error as false, which would drop the folder without a diagnostic.
fn is_role_folder(dir: &Path) -> Result<bool, String> {
    let stat = |path: &Path| match std::fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("stat {}: {error}", path.display())),
    };
    if !stat(dir)?.is_some_and(|meta| meta.is_dir()) {
        return Ok(false);
    }
    for marker in ["agent.md", "role.toml"] {
        if stat(&dir.join(marker))?.is_some_and(|meta| meta.is_file()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Parses one role folder's five file texts into its `agent.md` fields and folded spec. A folder
/// with no `agent.md` and no `extends` is no role, so it is `None`.
fn read_folder(
    name: String,
    dir: PathBuf,
    source: SeatSource,
    texts: RoleTexts,
    own_agent: bool,
    diagnostics: &mut Vec<String>,
) -> Result<Option<RoleFolder>, String> {
    let label = dir.join("agent.md").display().to_string();
    let parsed: RoleDir = texts
        .parse()
        .map_err(|error| format!("parse role folder {name}: {error}"))?;
    if !own_agent && parsed.role.extends.is_none() {
        return Ok(None);
    }
    files::check_deliverable(parsed.role.deliverable.as_deref(), &dir)?;
    let agent = if own_agent {
        crate::seat::parse_agent(&texts.agent, &label, diagnostics)?
    } else {
        AgentFile::default()
    };
    let agent_spec = if own_agent {
        agent.spec()
    } else {
        RoleSpec::default()
    };
    let spec = parsed.merge_into(&agent_spec);
    let mut sources = Sources::from_dir(&dir);
    sources.fields = attribute(&agent_spec, &parsed);
    sources.field_paths = sources
        .fields
        .iter()
        .map(|(field, file)| (*field, dir.join(file)))
        .collect();
    Ok(Some(RoleFolder {
        name,
        source,
        sources,
        dir,
        agent,
        spec,
        extends: parsed.role.extends.clone(),
        own_agent,
        inherited_thinking_level: None,
    }))
}

/// Folds every role that names a base with `extends` onto that base. The base of a role is the
/// nearest folder of the parent's name in `found`, which is in ascending precedence, so a project
/// role's base may sit in the agent directory and the reverse. A role that extends its own name
/// takes the folder of that name below it in precedence. The result holds one entry per entry of
/// `found`, in the same order: the folded role, or the reason it cannot fold. An entry the scan
/// could not read folds to its reason, and so does a role that names it as its base.
///
/// A chain may hold at most `max_depth` `extends` links. A cycle names the seats it runs through,
/// a missing base names the seat that asks for it, and a chain too deep names its first seat.
pub fn fold_extends(
    found: &[Result<RoleFolder, SkippedSeat>],
    max_depth: usize,
) -> Vec<Result<RoleFolder, String>> {
    let mut nearest: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, entry) in found.iter().enumerate() {
        nearest.insert(name_of(entry), index);
    }
    (0..found.len())
        .map(|index| fold_one(found, &nearest, index, max_depth, &[]))
        .collect()
}

/// The seat name an entry of [`scan`] stands for, whether it was read or not.
pub(crate) fn name_of(entry: &Result<RoleFolder, SkippedSeat>) -> &str {
    match entry {
        Ok(folder) => &folder.name,
        Err(skipped) => &skipped.name,
    }
}

/// Folds `found[index]` onto its base, and the base onto its own, down the chain. `chain` holds the
/// indices of the seats above this one, nearest last.
fn fold_one<'a>(
    found: &'a [Result<RoleFolder, SkippedSeat>],
    nearest: &BTreeMap<&'a str, usize>,
    index: usize,
    max_depth: usize,
    chain: &[usize],
) -> Result<RoleFolder, String> {
    let folder = match &found[index] {
        Ok(folder) => folder,
        Err(skipped) => return Err(skipped.reason.clone()),
    };
    let Some(parent) = folder.extends.as_deref() else {
        return Ok(folder.clone());
    };
    let names = |path: &[usize]| {
        path.iter()
            .map(|&seat| name_of(&found[seat]))
            .collect::<Vec<_>>()
            .join(" -> ")
    };
    if chain.contains(&index) {
        return Err(format!(
            "role `{}` is in an extends cycle: {} -> {}",
            folder.name,
            names(chain),
            folder.name
        ));
    }
    let mut path = chain.to_vec();
    path.push(index);
    if path.len() > max_depth {
        return Err(format!(
            "role `{}` extends a chain deeper than {max_depth}: {} -> {parent}",
            name_of(&found[path[0]]),
            names(&path),
        ));
    }
    let base = if parent == folder.name {
        match found[..index]
            .iter()
            .rposition(|other| name_of(other) == parent)
        {
            Some(base) => base,
            None => {
                return Err(format!(
                    "role `{}` extends itself, and no seat of that name sits below it: {} -> {}",
                    folder.name,
                    names(&path),
                    folder.name
                ));
            }
        }
    } else {
        match nearest.get(parent) {
            Some(&base) => base,
            None => {
                return Err(format!(
                    "role `{}` extends `{parent}`, which does not exist",
                    folder.name
                ));
            }
        }
    };
    let base = fold_one(found, nearest, base, max_depth, &path)?;
    Ok(inherit(folder, base))
}

/// `child` folded onto `base`, its parent already folded. The layers merge as
/// [`crate::merge::merge`] merges them: a scalar the child sets wins, lists union parent-first,
/// hooks merge per event. A child with its own `agent.md` keeps its own prompt, so the base's
/// prompt fragments drop out, and every `agent.md` field it leaves unset (model, thinking level,
/// spawn and delegation settings, output, template, MCP and extension lists, the compaction line, the cache lifetime)
/// takes the base's. A
/// child without one takes the base's `agent.md` under its own name and canary. A field the child's
/// files set keeps the child's file, and a field only the base sets keeps the base's file, so the
/// provenance of every field names the file that supplied it.
fn inherit(child: &RoleFolder, base: RoleFolder) -> RoleFolder {
    let mut parent = base.spec.clone();
    let inherited_thinking_level = crate::seat::thinking_level_of(&base);
    let agent = if child.own_agent {
        parent.prompt_fragments.clear();
        let mut agent = child.agent.clone();
        let from = &base.agent;
        if agent.models.is_empty() {
            agent.models = from.models.clone();
        }
        agent.spawns = agent.spawns.or_else(|| from.spawns.clone());
        agent.extension_hooks = agent.extension_hooks.or(from.extension_hooks);
        agent.extension_host_tools = agent.extension_host_tools.or(from.extension_host_tools);
        agent.persona_mode = agent.persona_mode.or(from.persona_mode);
        agent.delegation = agent.delegation.or(from.delegation);
        agent.spawn_class = agent.spawn_class.or(from.spawn_class);
        agent.output = agent.output.or_else(|| from.output.clone());
        agent.template = agent.template.or_else(|| from.template.clone());
        agent.compaction_threshold_tokens = agent
            .compaction_threshold_tokens
            .or(from.compaction_threshold_tokens);
        agent.cache_retention = agent.cache_retention.or(from.cache_retention);
        agent.mcp = agent.mcp.or_else(|| from.mcp.clone());
        if agent.mcp_exclude.is_empty() {
            agent.mcp_exclude = from.mcp_exclude.clone();
        }
        if agent.extension_tools.is_empty() {
            agent.extension_tools = from.extension_tools.clone();
        }
        agent
    } else {
        AgentFile {
            name: child.name.clone(),
            canary: Some(crate::seat::canary_name(&base.agent, &base.name)),
            thinking_level: None,
            ..base.agent.clone()
        }
    };
    let mut sources = child.sources.clone();
    for file in &mut sources.files {
        if file.path.is_none() {
            file.path = base.sources.path(file.file).map(Path::to_path_buf);
        }
    }
    for (field, from) in base.sources.fields {
        sources.fields.entry(field).or_insert(from);
    }
    for (field, path) in base.sources.field_paths {
        sources.field_paths.entry(field).or_insert(path);
    }
    RoleFolder {
        name: child.name.clone(),
        source: child.source,
        sources,
        dir: child.dir.clone(),
        agent,
        spec: crate::merge::merge(&parent, &child.spec),
        extends: child.extends.clone(),
        own_agent: child.own_agent,
        inherited_thinking_level,
    }
}

/// Names the project tree a run skipped, so an operator can see why a role did not load.
fn note_untrusted(project: &Path, roots: &RoleRoots, diagnostics: &mut Vec<String>) {
    let roles = project.join(&roots.roles);
    let agents = project.join(&roots.agents);
    if roles.is_dir() || agents.is_dir() {
        diagnostics.push(format!(
            "project role folders under {} ignored: the project is not trusted",
            project.display()
        ));
    }
}

