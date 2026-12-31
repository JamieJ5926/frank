//! Seats: the named child roles a `task` run can use, read from role folders and from the flat
//! `agents/*.md` files they replace.
//!
//! A seat's `agent.md` frontmatter gives `name` and `description`, and may give `tools`, `model`,
//! `thinkingLevel`, `spawns`, `delegation`, `spawnClass`, `offer`, `autoloadSkills`, `extensionTools`, `output`,
//! `maxToolCalls`, `wallSecs`, `compactionThresholdTokens`, `cacheRetention`, `canary`, `mcp`, `mcpExclude` and `personaMode`. Its body is the child's system prompt. The role
//! folder's four TOML files fold onto
//! those defaults through [`crate::merge::merge`]. Precedence by name is project, then agent dir,
//! then the agent directory, as in pi's subagent example (`agents.ts` at donor commit 746d995); a folder beats a
//! flat file of the same name, and having both is a diagnostic. The field rules follow the donor
//! `parseAgentFields` (discovery/helpers.ts). A folder whose `role.toml` names `extends` folds onto
//! its base seat first: [`crate::folder::fold_extends`].

use std::collections::BTreeMap;
use std::path::PathBuf;

use frank_types::{CacheRetention, Delegation, ThinkingLevel};
use serde_json::Value;

use crate::folder::{RoleFolder, RoleRoots};
use crate::frontmatter;
use crate::role::{KernelTier, RoleSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeatSource {
    /// A role an extension or a Claude plugin supplies.
    Extension,
    User,
    Project,
}

impl SeatSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Extension => "extension",
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// How a seat's `personaMode` changes its prompt. `Append` adds the seat's text after the default
/// prompt. `Replace` makes that text the whole prompt.
///
/// Source: `replace` follows deepseek-harness persona `complete` (`packages/preset/persona/src/index.ts`,
/// the `complete` flag). `mcp` select-only has no donor field (CmpSeats G-SEAT-MCP-SHAPE).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PersonaMode {
    #[default]
    Append,
    Replace,
}

/// Whether a run offers a seat by default. `Always` seats are always offered. `Factory` seats are
/// offered while `factory.enabled` is on, or once their name, or `*`, is in `enabledAgents`.
/// `OnRequest` seats are offered only when their name, or `*`, is in `enabledAgents`. An entry in
/// `enabledAgents` always wins, and `factory off` restores the old state without persisting anything.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Offer {
    #[default]
    Always,
    OnRequest,
    Factory,
}

/// What a seat may spawn: every seat (`*`), or the named ones.
#[derive(Debug, Clone, PartialEq)]
pub enum Spawns {
    All,
    Only(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct Seat {
    pub name: String,
    pub description: String,
    /// `None` means the seat names no tools and gets the caller's default set. A seat whose list
    /// is empty holds `Some` of no tools. The names are as the file wrote them; the coding harness
    /// maps them to its tool set.
    pub tools: Option<Vec<String>>,
    /// The `name(glob,glob)` scopes the seat's tool list gave, keyed by tool name. A tool the list
    /// names bare has no entry here.
    pub tool_scopes: BTreeMap<String, Vec<String>>,
    /// The `model` entries in file order: catalog ids, or `@role` names that `modelRoles` resolves.
    pub models: Vec<String>,
    pub thinking_level: Option<ThinkingLevel>,
    pub spawns: Option<Spawns>,
    /// The level this seat delegates at, from its `delegation` frontmatter. `None` takes the
    /// `prompt.delegation` setting, so a file that says nothing follows the config.
    pub delegation: Option<Delegation>,
    /// The lowest parent level that may spawn this seat, from its `spawnClass` frontmatter. `None`
    /// takes the default for the seat's kind, which the spawn check in the coding harness applies.
    pub spawn_class: Option<Delegation>,
    /// Whether a run offers this seat, from its `offer` frontmatter. See [`Seat::offered`].
    pub offer: Offer,
    pub autoload_skills: Vec<String>,
    /// The skills this seat may resolve on demand. `None` means the seat names no catalog: the catalog is then
    /// its autoload set (`skills::for_role`), so a seat naming neither key resolves none.
    pub skills_catalog: Option<Vec<String>>,
    /// Extension tool names this seat is granted. An absent key grants none, and does not inherit
    /// `defaultExtensionTools`.
    pub extension_tools: Vec<String>,
    /// Whether this seat's tool calls raise extension hooks.
    pub extension_hooks: bool,
    /// Whether an extension serving this seat may send `frank/tools/call`.
    pub extension_host_tools: bool,
    /// The `output` schema as the file wrote it, checked by the coding harness when the child is
    /// built. `None` when the seat names no `output`, or names `output: null`.
    pub output: Option<Value>,
    /// The named context files this seat reads. `None` keeps the caller's default set.
    pub context: Option<Vec<String>>,
    /// The `## ` sections of the global `AGENTS.md` this seat keeps. `None` keeps the whole file.
    pub context_sections: Option<Vec<String>>,
    /// The rule names this seat may receive. `None` means no rule.
    pub rules: Option<Vec<String>>,
    /// Whether an append-mode seat receives the always-apply rule pool.
    pub always_rules: bool,
    /// Tool calls the seat's child may make before it stops with a spent budget.
    pub max_tool_calls: Option<u32>,
    /// Wall-clock budget in seconds for the seat's child turn.
    pub wall_secs: Option<u64>,
    /// The token count at which this seat's session compacts, from `compactionThresholdTokens`.
    pub compaction_threshold_tokens: Option<u64>,
    /// How long this seat's prompt cache lives, from `cacheRetention`. `None` leaves it to the setting and the model row.
    pub cache_retention: Option<CacheRetention>,
    /// Model requests the seat's child may send.
    pub requests: Option<u32>,
    /// The eval kernel this seat's children run in.
    pub kernel: Option<KernelTier>,
    /// The lane template this seat renders, by name: `templates/<name>.md`. `None` falls back to the
    /// seat folder's `SYSTEM_TEMPLATE.md`, then `SUBAGENT_TEMPLATE.md`.
    pub template: Option<String>,
    /// The canary marker the seat declares; the load check falls back to the derived `SEAT-<NAME>`
    /// marker and fails the seat whose prompt carries neither.
    pub canary: Option<String>,
    /// The MCP servers this seat may use, by name. `None` means every plain server and each frank row
    /// its `extension_tools` reach. `Some` selects only the named servers, and `Some` of no names
    /// selects none.
    pub mcp: Option<Vec<String>>,
    /// The MCP server names this seat does not connect, from its `mcpExclude` frontmatter. Empty
    /// connects every server `mcp` left.
    pub mcp_exclude: Vec<String>,
    pub persona_mode: PersonaMode,
    pub body: String,
    pub source: SeatSource,
    /// Where this seat came from: the role folder for a folder role, and the `agents/*.md` file for
    /// the flat import path. `None` for a seat no file backs.
    pub dir: Option<PathBuf>,
    /// The folded value of every layer that set this seat.
    pub spec: RoleSpec,
}

/// A seat whose folder the loader skipped, because it did not read, fold or build: the seat's name
/// and the diagnostic the loader wrote for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedSeat {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct Seats {
    /// Sorted by name, one per name.
    pub seats: Vec<Seat>,
    pub diagnostics: Vec<String>,
    /// Every seat the loader skipped, in load order: at most one entry per name, for the nearest
    /// folder of that name when that folder is broken.
    pub skipped: Vec<SkippedSeat>,
}

impl Seat {
    /// Whether a run with `enabled` in its `enabledAgents` and `factory` as its `factory.enabled`
    /// offers this seat: an `Always` seat always is, a `Factory` seat while `factory` is on, and the
    /// others when their name or `*` is listed.
    pub fn offered(&self, enabled: &[String], factory: bool) -> bool {
        self.offer == Offer::Always
            || (self.offer == Offer::Factory && factory)
            || enabled.iter().any(|name| name == "*" || *name == self.name)
    }
}

impl Seats {
    /// Every seat the roots supply, then every problem found while reading them.
    ///
    /// Precedence, nearest first: a trusted project's folder, the project's flat file, the agent
    /// directory's folder, the agent directory's flat file. A folder and a flat
    /// file of one name under the same root are one diagnostic and the folder wins.
    pub fn load(roots: &RoleRoots) -> Self {
        Self::load_with(roots, &[])
    }

    /// `load` plus the roles an extension or a Claude plugin supplies from `extra`, one directory
    /// each. They rank before the agent directory's.
    pub fn load_with(roots: &RoleRoots, extra: &[PathBuf]) -> Self {
        let mut diagnostics = Vec::new();
        let found = crate::folder::scan_with(roots, extra, &mut diagnostics);
        let folded = crate::folder::fold_extends(&found, roots.max_extends_depth);
        let mut out = Seats::default();
        for (entry, folded) in found.iter().zip(folded) {
            let name = crate::folder::name_of(entry).to_owned();
            // The nearest folder of a name decides it: its outcome replaces a farther one's skip.
            out.skipped.retain(|skipped| skipped.name != name);
            match folded.and_then(|folder| build(folder, &mut diagnostics)) {
                Ok(seat) => match out.seats.iter_mut().find(|slot| slot.name == seat.name) {
                    // `found` arrives in ascending precedence, so the last seat of a name wins.
                    Some(slot) => *slot = seat,
                    None => out.seats.push(seat),
                },
                Err(error) => {
                    // The farther folders of this name were pushed first; a broken nearer one must not
                    // let them run in its place.
                    out.seats.retain(|seat| seat.name != name);
                    diagnostics.push(error.clone());
                    out.skipped.push(SkippedSeat {
                        name,
                        reason: error,
                    });
                }
            }
        }
        out.seats.sort_by(|a, b| a.name.cmp(&b.name));
        out.diagnostics = diagnostics;
        out
    }

    /// The diagnostic the loader wrote for seat `name`, when its folder was skipped.
    pub fn skip_reason(&self, name: &str) -> Option<&str> {
        self.skipped
            .iter()
            .find(|skipped| skipped.name == name)
            .map(|skipped| skipped.reason.as_str())
    }

    /// The diagnostic of every seat the loader skipped, in load order.
    pub fn canary_skips(&self) -> impl Iterator<Item = &str> {
        self.skipped.iter().map(|skipped| skipped.reason.as_str())
    }
}

/// Folds one role folder's frontmatter and TOML into the seat a child run reads.
fn build(folder: RoleFolder, diagnostics: &mut Vec<String>) -> Result<Seat, String> {
    let agent = &folder.agent;
    let spec = &folder.spec;
    if agent.name != folder.name {
        diagnostics.push(format!(
            "{}: agent.md declares name {:?} in role folder {:?}; the folder name is the seat",
            folder.label(),
            agent.name,
            folder.name
        ));
    }
    // A role.toml model replaces the frontmatter candidate list, because it is the later layer;
    // its `fallback_chain` names the seats to try next. Without one, every `agent.md` model is
    // tried in file order.
    let role_model = folder.sources.field("model") == Some("role.toml");
    let models = match (&spec.model, role_model) {
        (Some(model), true) => std::iter::once(model.clone())
            .chain(spec.fallback_chain.clone().unwrap_or_default())
            .collect(),
        (Some(_), false) => agent
            .models
            .iter()
            .cloned()
            .chain(spec.fallback_chain.clone().unwrap_or_default())
            .collect(),
        (None, _) => Vec::new(),
    };
    let thinking_level = thinking_level_of(&folder);
    // A seat whose prompt does not carry its canary fails the load: the `canary` the agent.md
    // declares, else the derived `SEAT-<NAME>` marker every seat file must carry.
    let canary = canary_name(agent, &folder.name);
    // The same prompt text the child's role block carries (`frank-runtime` `role_block`), so the
    // check passes exactly when the marker reaches the child.
    let prompt = if spec.prompt_fragments.is_empty() {
        agent.body.clone()
    } else {
        spec.prompt_fragments.join("\n\n")
    };
    if !prompt.contains(&canary) {
        return Err(format!(
            "{}: seat {} does not carry its canary marker {canary:?}; a seat whose prompt lacks its canary fails the load",
            folder.label(),
            folder.name
        ));
    }
    Ok(Seat {
        name: folder.name.clone(),
        description: agent.description.clone(),
        tools: spec.tools_allow.clone(),
        tool_scopes: agent.tool_scopes.clone(),
        models,
        thinking_level,
        spawns: agent.effective_spawns(),
        delegation: agent.delegation,
        spawn_class: agent.spawn_class,
        offer: agent.offer,
        autoload_skills: spec.skills_autoload.clone().unwrap_or_default(),
        skills_catalog: spec.skills_catalog.clone(),
        extension_tools: agent.extension_tools.clone(),
        extension_hooks: agent.extension_hooks.unwrap_or(true),
        extension_host_tools: agent.extension_host_tools.unwrap_or(true),
        output: agent.output.clone(),
        context: spec.context.clone(),
        context_sections: spec.context_sections.clone(),
        rules: spec.rules.clone(),
        always_rules: spec.always_rules.unwrap_or(true),
        max_tool_calls: spec.max_tool_calls,
        wall_secs: spec.wall_secs,
        compaction_threshold_tokens: agent.compaction_threshold_tokens,
        cache_retention: agent.cache_retention,
        requests: spec.requests,
        kernel: spec.kernel,
        template: agent.template.clone(),
        canary: agent.canary.clone(),
        mcp: agent.mcp.clone(),
        mcp_exclude: agent.mcp_exclude.clone(),
        persona_mode: agent.persona_mode.unwrap_or_default(),
        body: agent.body.clone(),
        source: folder.source,
        dir: Some(folder.dir.clone()),
        spec: spec.clone(),
    })
}

/// The thinking level a folder resolves to. The folder's own role.toml `reasoning` is the later
/// layer of its own files, so it beats the folder's own agent.md `thinkingLevel`. A `reasoning` a
/// base's role.toml supplies does not count here: `inherited_thinking_level` already holds the
/// level the base resolved to, reasoning included.
pub(crate) fn thinking_level_of(folder: &RoleFolder) -> Option<ThinkingLevel> {
    let reasoning = folder
        .spec
        .reasoning
        .as_ref()
        .and_then(|effort| ThinkingLevel::from_name(effort.as_str()));
    let own_role_toml =
        folder.sources.field_path("reasoning") == Some(folder.dir.join("role.toml").as_path());
    let level = if own_role_toml {
        reasoning.or(folder.agent.thinking_level)
    } else {
        folder.agent.thinking_level
    };
    level.or(folder.inherited_thinking_level)
}

/// The canary marker a seat's prompt must carry: the `canary` its `agent.md` declares, else the
/// derived `SEAT-<NAME>` marker.
pub(crate) fn canary_name(agent: &AgentFile, name: &str) -> String {
    agent
        .canary
        .clone()
        .unwrap_or_else(|| format!("SEAT-{}", name.to_uppercase()))
}

/// The fields `agent.md` itself sets, before the folder's TOML folds onto them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AgentFile {
    pub name: String,
    pub description: String,
    pub tools: Option<Vec<String>>,
    pub tool_scopes: BTreeMap<String, Vec<String>>,
    pub models: Vec<String>,
    pub thinking_level: Option<ThinkingLevel>,
    /// The `spawns` value the file names, `None` when it names none. See [`AgentFile::effective_spawns`].
    pub spawns: Option<Spawns>,
    pub delegation: Option<Delegation>,
    pub spawn_class: Option<Delegation>,
    pub offer: Offer,
    pub autoload_skills: Option<Vec<String>>,
    pub extension_tools: Vec<String>,
    /// `None` when the file does not name `extensionHooks`; the seat then takes `true`.
    pub extension_hooks: Option<bool>,
    /// `None` when the file does not name `extensionHostTools`; the seat then takes `true`.
    pub extension_host_tools: Option<bool>,
    pub output: Option<Value>,
    pub max_tool_calls: Option<u32>,
    pub wall_secs: Option<u64>,
    pub compaction_threshold_tokens: Option<u64>,
    /// How long this seat's prompt cache lives, from `cacheRetention`. `None` leaves it to the setting and the model row.
    pub cache_retention: Option<CacheRetention>,
    pub template: Option<String>,
    /// The canary marker this file declares, or none.
    pub canary: Option<String>,
    pub mcp: Option<Vec<String>>,
    /// The MCP server names this file excludes, from `mcpExclude`.
    pub mcp_exclude: Vec<String>,
    /// `None` when the file does not name `personaMode`; the seat then takes `Append`.
    pub persona_mode: Option<PersonaMode>,
    pub body: String,
}

impl AgentFile {
    /// The seat's spawn rule: the `spawns` the file names, else `All` when its tools include `task`,
    /// the inference the donor makes for seats written before `spawns` existed.
    pub fn effective_spawns(&self) -> Option<Spawns> {
        self.spawns.clone().or_else(|| {
            self.tools
                .iter()
                .flatten()
                .any(|name| name.eq_ignore_ascii_case("task"))
                .then_some(Spawns::All)
        })
    }

    /// The spec layer this file sets: its body as the first prompt fragment, its model, tools,
    /// skills and budgets.
    pub fn spec(&self) -> RoleSpec {
        RoleSpec {
            model: self.models.first().cloned(),
            tools_allow: self.tools.clone(),
            skills_autoload: self.autoload_skills.clone(),
            prompt_fragments: vec![self.body.clone()],
            max_tool_calls: self.max_tool_calls,
            wall_secs: self.wall_secs,
            ..RoleSpec::default()
        }
    }
}

impl PartialEq for Seat {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.description == other.description
            && self.tools == other.tools
            && self.tool_scopes == other.tool_scopes
            && self.models == other.models
            && self.thinking_level == other.thinking_level
            && self.spawns == other.spawns
            && self.delegation == other.delegation
            && self.spawn_class == other.spawn_class
            && self.offer == other.offer
            && self.autoload_skills == other.autoload_skills
            && self.extension_tools == other.extension_tools
            && self.extension_hooks == other.extension_hooks
            && self.extension_host_tools == other.extension_host_tools
            && self.output == other.output
            && self.max_tool_calls == other.max_tool_calls
            && self.wall_secs == other.wall_secs
            && self.compaction_threshold_tokens == other.compaction_threshold_tokens
            && self.cache_retention == other.cache_retention
            && self.requests == other.requests
            && self.kernel == other.kernel
            && self.template == other.template
            && self.canary == other.canary
            && self.mcp == other.mcp
            && self.mcp_exclude == other.mcp_exclude
            && self.persona_mode == other.persona_mode
            && self.body == other.body
            && self.source == other.source
            && self.dir == other.dir
            && self.spec == other.spec
    }
}

pub(crate) fn bool_flag(
    value: Option<&Value>,
    key: &str,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Option<bool> {
    match value {
        None => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(other) => {
            diagnostics.push(format!("{label}: {key} must be true or false, got {other}"));
            None
        }
    }
}

/// Parses one `agent.md`. `label` names the file in the `diagnostics` a skipped value adds.
pub(crate) fn parse_agent(
    text: &str,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Result<AgentFile, String> {
    // The donor strips HTML comments from the whole file before parsing (frontmatter.ts:5, :145).
    let stripped = strip_html_comments(text);
    let doc = frontmatter::parse(&stripped).map_err(|e| format!("{label}: {e}"))?;
    // The donor renames kebab-case keys to camelCase (frontmatter.ts:10, :21, :139-140).
    let fields = camel_case_keys(&doc.fields);
    let text_field = |key: &str| fields.get(key).and_then(Value::as_str).map(str::to_owned);
    // The donor rejects a seat whose description is empty (helpers.ts:315-317).
    let (Some(name), Some(description)) = (
        text_field("name"),
        text_field("description").filter(|description| !description.is_empty()),
    ) else {
        return Err(format!("{label}: missing name or description"));
    };
    let extension_tools = extension_tools_of(fields.get("extensionTools"), label, diagnostics);
    let (tools, tool_scopes) = tool_list(fields.get("tools"), label, diagnostics);
    Ok(AgentFile {
        name,
        description,
        tools,
        tool_scopes,
        models: list_of(fields.get("model")),
        thinking_level: parse_thinking_level(fields.get("thinkingLevel"), label, diagnostics),
        spawns: parse_spawns(fields.get("spawns"), label, diagnostics),
        delegation: parse_level("delegation", fields.get("delegation"), label, diagnostics),
        spawn_class: parse_level("spawnClass", fields.get("spawnClass"), label, diagnostics),
        offer: parse_offer(fields.get("offer"), label, diagnostics),
        autoload_skills: fields
            .get("autoloadSkills")
            .map(|value| list_of(Some(value))),
        extension_tools,
        extension_hooks: bool_flag(
            fields.get("extensionHooks"),
            "extensionHooks",
            label,
            diagnostics,
        ),
        extension_host_tools: bool_flag(
            fields.get("extensionHostTools"),
            "extensionHostTools",
            label,
            diagnostics,
        ),
        output: match doc.fields.get("output") {
            None | Some(Value::Null) => None,
            Some(schema) => Some(schema.clone()),
        },
        max_tool_calls: budget(
            fields.get("maxToolCalls"),
            "maxToolCalls",
            label,
            diagnostics,
        ),
        wall_secs: budget(fields.get("wallSecs"), "wallSecs", label, diagnostics),
        compaction_threshold_tokens: budget(
            fields.get("compactionThresholdTokens"),
            "compactionThresholdTokens",
            label,
            diagnostics,
        ),
        cache_retention: parse_cache_retention(fields.get("cacheRetention"), label, diagnostics),
        template: text_field("template").filter(|name| !name.is_empty()),
        canary: text_field("canary").filter(|canary| !canary.is_empty()),
        mcp: parse_mcp(fields.get("mcp"), label, diagnostics),
        mcp_exclude: mcp_exclude_of(fields.get("mcpExclude"), label, diagnostics),
        persona_mode: parse_persona_mode(fields.get("personaMode"), label, diagnostics),
        body: doc.body,
    })
}

/// `mcp` is a list of server names or a comma-separated string. Another shape is a diagnostic, and
/// the seat selects no server.
fn parse_mcp(
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Option<Vec<String>> {
    match value {
        None => None,
        Some(Value::Array(_) | Value::String(_)) => Some(list_of(value)),
        Some(other) => {
            diagnostics.push(format!(
                "{label}: mcp must be a list of server names, got {other}"
            ));
            Some(Vec::new())
        }
    }
}

/// `personaMode` is `append` or `replace`, trimmed and case-sensitive. An absent key is `None`; any
/// other value is a diagnostic and `None`.
fn parse_persona_mode(
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Option<PersonaMode> {
    let value = value?;
    match value.as_str().map(str::trim) {
        Some("append") => Some(PersonaMode::Append),
        Some("replace") => Some(PersonaMode::Replace),
        _ => {
            diagnostics.push(format!(
                "{label}: personaMode must be append or replace, got {value}"
            ));
            None
        }
    }
}

/// `cacheRetention` is `short`, `long` or `none`. An absent key is `None`; any other value is a
/// diagnostic and `None`, so the seat still loads and follows the setting and the model row.
fn parse_cache_retention(
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Option<CacheRetention> {
    let value = value?;
    match value.as_str().and_then(CacheRetention::from_name) {
        Some(retention) => Some(retention),
        None => {
            diagnostics.push(format!(
                "{label}: cacheRetention must be short, long or none, got {value}"
            ));
            None
        }
    }
}

/// A `tools` list: the names as written, and the `name(glob,glob)` scopes. An absent or empty list
/// gives `None`, which means the caller's defaults. A value that is neither a list of strings nor a
/// string is a diagnostic, and the seat gets no tools rather than the defaults. A malformed entry
/// is a diagnostic and is dropped: it never grants its tool unscoped, and it keeps the seat from
/// falling back to the defaults.
fn tool_list(
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> (Option<Vec<String>>, BTreeMap<String, Vec<String>>) {
    let entries = match value {
        None | Some(Value::String(_)) => list_of(value),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => list_of(value),
        Some(other) => {
            diagnostics.push(format!(
                "{label}: tools must be a list of tool names, got {other}"
            ));
            return (Some(Vec::new()), BTreeMap::new());
        }
    };
    let mut names = Vec::new();
    let mut scopes = BTreeMap::new();
    let mut malformed = false;
    for entry in entries {
        match crate::tool_scope::split_tool_entry(&entry) {
            Ok((name, Some(globs))) => {
                scopes.insert(name.clone(), globs);
                names.push(name);
            }
            Ok((name, None)) => names.push(name),
            Err(reason) => {
                malformed = true;
                diagnostics.push(format!(
                    "{label}: tools entry {entry:?} is malformed: {reason}; the form is name or name(glob,glob)"
                ));
            }
        }
    }
    let tools = (malformed || !names.is_empty()).then_some(names);
    (tools, scopes)
}

/// A seat's `extensionTools` must be a list or a comma-separated string; another shape is named
/// and the seat gets no extension tools.
fn extension_tools_of(
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Vec<String> {
    match value {
        None | Some(Value::Array(_) | Value::String(_)) => list_of(value),
        Some(other) => {
            diagnostics.push(format!(
                "{label}: extensionTools must be a list, got {other}"
            ));
            Vec::new()
        }
    }
}

/// A seat's `mcpExclude` must be a list; another shape is named and the seat excludes nothing.
fn mcp_exclude_of(
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Vec<String> {
    match value {
        None => Vec::new(),
        Some(Value::Array(_)) => list_of(value),
        Some(other) => {
            diagnostics.push(format!("{label}: mcpExclude must be a list, got {other}"));
            Vec::new()
        }
    }
}

/// A budget key must be a number. A value of another shape is named and the seat keeps no budget.
fn budget<T: std::str::FromStr + Copy>(
    value: Option<&Value>,
    key: &str,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Option<T> {
    let value = value?;
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        other => {
            diagnostics.push(format!("{label}: {key} must be a number, got {other}"));
            return None;
        }
    };
    match text.parse::<T>() {
        Ok(parsed) => Some(parsed),
        Err(_) => {
            diagnostics.push(format!("{label}: invalid {key}: {text:?}"));
            None
        }
    }
}

/// `thinkingLevel` selectors, as the donor's `THINKING_LEVEL_BY_SELECTOR` spells them
/// (packages/tui/src/thinking.ts:59-68), each with the Frank level it stands for. `inherit` holds
/// no level, so the seat takes the level the runtime falls back to: its model's
/// `defaultThinkingLevel`, or the caller's level when the seat names no model that resolves.
const THINKING_SELECTORS: [(&str, Option<ThinkingLevel>); 8] = [
    ("inherit", None),
    ("off", Some(ThinkingLevel::Off)),
    ("minimal", Some(ThinkingLevel::Minimal)),
    ("low", Some(ThinkingLevel::Low)),
    ("medium", Some(ThinkingLevel::Medium)),
    ("high", Some(ThinkingLevel::High)),
    ("xhigh", Some(ThinkingLevel::Xhigh)),
    ("max", Some(ThinkingLevel::Max)),
];

/// The level a selector names: `Some(None)` for `inherit`, `None` for a spelling no selector
/// matches. An exact name wins. Otherwise a prefix of two or more bytes names the one selector it
/// starts, and an ambiguous prefix names none (donor `getOwnSelector`, thinking.ts:70-79).
fn resolve_thinking_selector(text: &str) -> Option<Option<ThinkingLevel>> {
    if let Some((_, level)) = THINKING_SELECTORS.iter().find(|(name, _)| *name == text) {
        return Some(*level);
    }
    if text.len() < 2 {
        return None;
    }
    let mut prefixed = THINKING_SELECTORS
        .iter()
        .filter(|(name, _)| name.starts_with(text));
    match (prefixed.next(), prefixed.next()) {
        (Some((_, level)), None) => Some(*level),
        _ => None,
    }
}

/// `thinkingLevel` through the selector table. A spelling no selector matches is a diagnostic, and
/// the seat loads without a level.
fn parse_thinking_level(
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Option<ThinkingLevel> {
    let text = match value? {
        Value::String(text) => text,
        other => {
            diagnostics.push(format!(
                "{label}: thinkingLevel must be a string, got {other}"
            ));
            return None;
        }
    };
    match resolve_thinking_selector(text) {
        Some(level) => level,
        None => {
            diagnostics.push(format!("{label}: unknown thinkingLevel \"{text}\""));
            None
        }
    }
}

/// A frontmatter key that names a delegation level: `delegation` (the level this seat delegates
/// at) and `spawnClass` (the lowest parent level that may spawn it). A value off the ladder is a
/// diagnostic naming `key`, and the seat loads without that level.
fn parse_level(
    key: &str,
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Option<Delegation> {
    let text = match value? {
        Value::String(text) => text,
        other => {
            diagnostics.push(format!("{label}: {key} must be a string, got {other}"));
            return None;
        }
    };
    match Delegation::from_name(text) {
        Some(level) => Some(level),
        None => {
            diagnostics.push(format!(
                "{label}: unknown {key} \"{text}\"; the levels are off, swarm, delegate, orchestrate"
            ));
            None
        }
    }
}

/// `offer` is `on-request` or `factory`. An absent key is `Always`; any other value is a diagnostic
/// and `Always`.
fn parse_offer(value: Option<&Value>, label: &str, diagnostics: &mut Vec<String>) -> Offer {
    let Some(value) = value else {
        return Offer::Always;
    };
    match value.as_str().map(str::trim) {
        Some("on-request") => Offer::OnRequest,
        Some("factory") => Offer::Factory,
        _ => {
            diagnostics.push(format!(
                "{label}: offer must be on-request or factory, got {value}"
            ));
            Offer::Always
        }
    }
}

/// `spawns` is `All` for `*` (a list entry `*` counts too), else the listed seat names. A key that
/// is absent is `None`; a value that is not a string or list is a diagnostic and `None`.
/// [`AgentFile::effective_spawns`] applies the task inference.
fn parse_spawns(
    value: Option<&Value>,
    label: &str,
    diagnostics: &mut Vec<String>,
) -> Option<Spawns> {
    match value {
        None => None,
        Some(Value::String(_) | Value::Array(_)) => {
            let entries = list_of(value);
            Some(if entries.iter().any(|entry| entry == "*") {
                Spawns::All
            } else {
                Spawns::Only(entries)
            })
        }
        Some(other) => {
            diagnostics.push(format!(
                "{label}: spawns must be a list of seat names or *, got {other}"
            ));
            None
        }
    }
}

/// The donor strips every `<!-- ... -->` before parsing (frontmatter.ts:5), so no comment reaches a
/// prompt. An opener with no closer is left in place, as the donor regex leaves it.
fn strip_html_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("<!--") {
        let Some(close) = rest[open + 4..].find("-->") else {
            break;
        };
        out.push_str(&rest[..open]);
        rest = &rest[open + 4 + close + 3..];
    }
    out.push_str(rest);
    out
}

/// The donor's `kebabToCamel` (frontmatter.ts:10): a `-` before an ASCII lowercase letter becomes that
/// letter, uppercased.
fn kebab_to_camel(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    let mut chars = key.chars().peekable();
    while let Some(c) = chars.next() {
        match chars.peek() {
            Some(next) if c == '-' && next.is_ascii_lowercase() => {
                out.push(next.to_ascii_uppercase());
                chars.next();
            }
            _ => out.push(c),
        }
    }
    out
}

/// The donor's `normalizeFrontmatterKeys` (frontmatter.ts:21) camel-cases every object key at each depth.
/// Two keys that rename to one resolve to the later line, as in the donor, because the map keeps the
/// file's key order (`serde_json` `preserve_order`, see the workspace `Cargo.toml`).
fn camel_case_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (kebab_to_camel(key), camel_case_keys(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(camel_case_keys).collect()),
        other => other.clone(),
    }
}

/// A list of strings, or a comma-separated string (donor `parseArrayOrCSV`). Entries are trimmed and
/// empties dropped, and that trimming is Frank's. The donor trims only the comma-string branch
/// (helpers.ts:189-194) and keeps whitespace and empties in an array (helpers.ts:199-205). Any
/// other shape gives no entries.
pub(crate) fn list_of(value: Option<&Value>) -> Vec<String> {
    let raw: Vec<String> = match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) => text.split(',').map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    raw.iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

