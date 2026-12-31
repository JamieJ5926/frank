//! Source: pi packages/coding-agent/src/cli/args.ts@746d995 (tool, thinking, prompt, offline and api-key flags).

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use anyhow::{Result, bail};
use frank_mcp::mcp::config::{
    LoadedMcpConfig, McpExposure, McpServerConfig, McpServerEntry, McpTransport, Scope,
};
use frank_rpc::commands::open::McpServerSpec;
use frank_types::{ApprovalMode, ThinkingLevel};
use serde::{Deserialize, Serialize};

use crate::runtime::setup::resolve_tool_names;
use frank_tool_api::dispatch::glob_matches;
use frank_types::ToolName;

/// What the command line does to the built-in tool list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ToolSelection {
    /// The settings' `defaultTools`; no tool flag was given.
    #[default]
    Settings,
    /// `--tools` as pi reads it: built-in names, `*` globs, `mcp__` names, or only `+name`/`-name`
    /// modifiers over the default list.
    Only(Vec<String>),
    /// No built-in tools; MCP tools stay (`--no-builtin-tools`).
    BuiltinNone,
    /// No tools at all, MCP included (`--no-tools`).
    AllNone,
}

/// The key `--api-key` gives, held in memory. Its `Debug` shows no part of it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RunApiKey(String);

impl RunApiKey {
    pub fn new(key: &str) -> Self {
        Self(key.to_owned())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RunApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RunApiKey(**redacted**)")
    }
}

/// The choices a chat was opened with or last set that its session file does not say. A daemon records
/// them beside the session, so the chat it loads again runs as before.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChatChoices {
    pub plan: bool,
    pub vibe: bool,
    pub fast: bool,
    pub no_subagents: bool,
    pub trust: Option<bool>,
    pub approval_mode: Option<ApprovalMode>,
    /// What `tools.approvalMode` said when `approval_mode` was given.
    pub approval_baseline: Option<ApprovalMode>,
    pub enabled_models: Option<Vec<String>>,
    pub no_context_files: bool,
    pub no_skills: bool,
    pub no_prompt_templates: bool,
    pub no_extensions: bool,
    pub no_mcp: bool,
}

/// The command line's overrides for one run, layered over the settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOverrides {
    pub advisor: bool,
    /// `--provider`: the provider a bare `--model` id is looked up under.
    pub provider: Option<String>,
    /// `--thinking`: the level for this run, over a resumed session's saved level.
    pub thinking: Option<ThinkingLevel>,
    /// `--prewalk`: start this print run on `prewalk.model` and hand over to the seat model at the first edit.
    pub prewalk: bool,
    /// `--tools`, `--no-builtin-tools` and `--no-tools`.
    pub tools: ToolSelection,
    /// `--exclude-tools`: names removed after the selection above.
    pub exclude_tools: Vec<String>,
    /// `--allow`, and `--read-only` as `read-only`: the run's tool gate, over `tools.allow`.
    pub allow: Option<frank_tool_api::dispatch::ToolAllow>,
    /// `--read-root`, in the order given, over `tools.readRoots`.
    pub read_roots: Vec<String>,
    /// `--approval-mode`, over `tools.approvalMode` for one run.
    pub approval_mode: Option<frank_types::ApprovalMode>,
    /// What `tools.approvalMode` said when `approval_mode` was given. Only a chat loaded again from a
    /// record sets it on the way in; see [`RunOverrides::under_settings`].
    pub approval_baseline: Option<ApprovalMode>,
    /// `--system-prompt`: replaces the preamble, tools and rules sections.
    pub system_prompt: Option<String>,
    /// `--append-system-prompt`, in order, in place of `APPEND_SYSTEM.md`.
    pub append_system_prompt: Vec<String>,
    /// `--offline`: no MCP servers connect; a new session carries it to the daemon, as `--no-mcp` is carried.
    pub offline: bool,
    /// `--no-mcp`: no MCP servers connect or load, built-in tools stay on.
    pub no_mcp: bool,
    /// The MCP servers an editor gives this session (ACP `mcpServers`). They connect beside the configured
    /// servers for this session only.
    pub mcp_servers: Vec<frank_rpc::commands::open::McpServerSpec>,
    /// `--models`: the list that replaces enabledModels for this run, None keeps the setting.
    pub enabled_models: Option<Vec<String>>,
    /// `--no-context-files`: no context files are read for this run.
    pub no_context_files: bool,
    /// `--no-skills`: no skills load for this run.
    pub no_skills: bool,
    /// `--no-prompt-templates`: no prompt templates load for this run.
    pub no_prompt_templates: bool,
    /// `--no-themes`: the chat uses the built-in default look for this run.
    pub no_themes: bool,
    /// `--no-extensions`: TypeScript extensions do not load for this run.
    pub no_extensions: bool,
    /// `--plan`: start the run in plan mode.
    pub plan: bool,
    /// A live `/subagents off`: the chat's rebuilds (`/new`, `/resume`) start without `task`.
    pub no_subagents: bool,
    /// Start in vibe mode: a chat loaded again that was in it. `/new` and `/resume` leave it.
    pub vibe: bool,
    /// `--api-key`: the key for the provider this run resolves, in place of the row's credential.
    pub api_key: Option<RunApiKey>,
    /// `--profile`, `FRANK_PROFILE`, a daemon open request's profile or a `/profile` switch: the
    /// profile this session runs, over `activeProfile`.
    pub profile: Option<String>,
    /// A print-mode run: `-p`, a bare message, or piped stdin (the same signal `run.rs` computes
    /// as `print_mode`), whether or not it continues or names a session. Print isolation reads
    /// this: the run mounts as no root chat, takes no todo reminders and no workspace todo list,
    /// and stays in process. Profile pinning does not read it; see `print_new_session`.
    pub print: bool,
    /// A text print run that opens a new session (`-p` or a bare message, with no `-c`,
    /// `--session`, `--fork` or `--session-id`; piped stdin alone does not count): with no
    /// `profile`, it takes `printProfile`. See `pinned_profile`.
    pub print_new_session: bool,
    /// The run ends without its end-of-session memory pass: no extraction call and no memory write. The doctor model probe sets it.
    pub no_memory_pass: bool,
}

/// An editor's `env` or header value, written so that resolving it gives it back unchanged: the value
/// is what the server expects, not an `mcp.json` template that reads variables or runs a `!command`.
fn literal(values: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(key, value)| {
            let value = value.replace('$', "$$");
            let value = match value.strip_prefix('!') {
                Some(rest) => format!("$!{rest}"),
                None => value,
            };
            (key.clone(), value)
        })
        .collect()
}

/// Adds the editor's MCP servers to a session's config. One with a configured server's name replaces
/// that server for the session. Used by the build and by `/reload`, so both see the same servers.
pub fn add_editor_mcp(config: &mut LoadedMcpConfig, specs: &[McpServerSpec], cwd: &Path) {
    for spec in specs {
        let (name, transport) = match spec {
            McpServerSpec::Stdio {
                name,
                command,
                args,
                env,
            } => (
                name,
                McpTransport::Stdio {
                    command: command.clone(),
                    args: args.clone(),
                    env: literal(env),
                    cwd: None,
                },
            ),
            McpServerSpec::Http { name, url, headers } => (
                name,
                McpTransport::Http {
                    url: url.clone(),
                    headers: literal(headers),
                },
            ),
        };
        config.servers.retain(|entry| entry.name != *name);
        config.servers.push(McpServerEntry {
            name: name.clone(),
            scope: Scope::Project,
            source: cwd.to_path_buf(),
            override_source: None,
            config: McpServerConfig {
                enabled: true,
                timeout_secs: None,
                exposure: McpExposure::Direct,
                tool_exposure: Vec::new(),
                description: None,
                transport,
                frank: None,
                oauth: None,
                editor: true,
            },
        });
    }
}

impl RunOverrides {
    /// The profile this run pins: `profile` when it names one, else `print_profile` for a print
    /// run that opens a new session (`print_new_session`). An empty `print_profile` pins none,
    /// so `activeProfile` decides.
    pub fn pinned_profile(&self, print_profile: &str) -> Option<String> {
        self.profile.clone().or_else(|| {
            (self.print_new_session && !print_profile.is_empty()).then(|| print_profile.to_owned())
        })
    }

    /// These overrides as a chat built under `settings` (`tools.approvalMode`) keeps them. A recorded
    /// `approval_mode` is dropped when `tools.approvalMode` changed since it was given: the modes restrict
    /// different calls, so no order says which is stricter, and a reload never widens what the person
    /// has since changed.
    pub(crate) fn under_settings(&self, settings: ApprovalMode) -> Self {
        let mut kept = self.clone();
        if kept.approval_baseline.is_some_and(|then| then != settings) {
            kept.approval_mode = None;
        }
        kept.approval_baseline = kept
            .approval_mode
            .map(|_| kept.approval_baseline.unwrap_or(settings));
        kept
    }

    /// The built-in tools this run enables, in the order the selection gives them.
    pub fn tool_names(&self, defaults: &[String]) -> Result<Vec<ToolName>> {
        let mut names = match &self.tools {
            ToolSelection::Settings => resolve_tool_names(defaults)?,
            ToolSelection::Only(entries) => {
                only_tools(&listed_names(entries).collect::<Vec<_>>(), defaults)?
            }
            ToolSelection::BuiltinNone | ToolSelection::AllNone => Vec::new(),
        };
        for entry in listed_names(&self.exclude_tools).filter(|entry| !is_mcp(entry)) {
            for excluded in builtins_named(entry, "--exclude-tools")? {
                names.retain(|tool| *tool != excluded);
            }
        }
        Ok(names)
    }

    /// The built-in tools a run was offered when it named a tool flag ([`ToolSelection::Only`],
    /// `--no-builtin-tools`, `--no-tools` or `--exclude-tools`), which bound every child it spawns.
    /// `None` when it named none, so a child keeps the list its seat gives it.
    pub fn tool_ceiling(&self, defaults: &[String]) -> Result<Option<Vec<ToolName>>> {
        let excludes = listed_names(&self.exclude_tools).next().is_some();
        if matches!(self.tools, ToolSelection::Settings) && !excludes {
            return Ok(None);
        }
        Ok(Some(self.tool_names(defaults)?))
    }

    /// False under `--no-mcp`, and under `--no-tools`, which removes MCP tools with the built-in
    /// ones.
    pub fn mcp_enabled(&self) -> bool {
        !self.no_mcp && !matches!(self.tools, ToolSelection::AllNone)
    }

    /// `--thinking` when given, else the resumed session's saved level when it parses, else `settings`.
    pub fn thinking(&self, saved: Option<&str>, settings: ThinkingLevel) -> ThinkingLevel {
        self.thinking
            .or_else(|| saved.and_then(ThinkingLevel::from_name))
            .unwrap_or(settings)
    }
}

/// The entries of a `--tools` or `--exclude-tools` list as pi reads them: trimmed, with empty ones
/// dropped.
fn listed_names(names: &[String]) -> impl Iterator<Item = &str> {
    names
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
}

/// The built-in tools `--tools` names, as pi's `--tools` takes them. A list with a `+name` or
/// `-name` entry is a modifier list: it starts from the default list, every entry must be a
/// modifier, and each applies in order. Otherwise each entry is a name or a `*` glob; a glob that
/// matches no built-in is not an error, since an MCP tool may match it at run time. `mcp__`
/// entries name MCP tools, which the tool gate filters, so they are not built-ins here.
fn only_tools(entries: &[&str], defaults: &[String]) -> Result<Vec<ToolName>> {
    let modifiers = entries.iter().filter(|entry| is_modifier(entry)).count();
    if modifiers == 0 {
        let mut tools = Vec::new();
        for entry in entries.iter().filter(|entry| !is_mcp(entry)) {
            tools.extend(builtins_named(entry, "--tools")?);
        }
        return Ok(tools);
    }
    if modifiers < entries.len() {
        bail!("--tools: tool names cannot be mixed with +name or -name entries");
    }
    let mut tools = resolve_tool_names(defaults)?;
    for entry in entries {
        if entry.contains('*') {
            bail!("--tools: +name and -name entries take exact tool names, not patterns: {entry}");
        }
        let (sign, name) = entry.split_at(1);
        if is_mcp(name) {
            continue;
        }
        let tool = tool_named(name, "--tools")?;
        if sign == "+" {
            if !tools.contains(&tool) {
                tools.push(tool);
            }
        } else {
            tools.retain(|listed| *listed != tool);
        }
    }
    Ok(tools)
}

/// The built-in tools one `--tools` or `--exclude-tools` entry names: the name itself, or every
/// built-in a `*` glob matches. An exact name that is not a built-in is an error; a glob matching
/// no built-in is empty, not an error, because an MCP tool may match it at run time.
fn builtins_named(entry: &str, flag: &str) -> Result<Vec<ToolName>> {
    if !entry.contains('*') {
        return Ok(vec![tool_named(entry, flag)?]);
    }
    Ok(crate::tool_table::names()
        .filter(|tool| glob_matches(entry, tool.as_str()))
        .collect())
}

fn is_modifier(entry: &str) -> bool {
    entry.starts_with('+') || entry.starts_with('-')
}

fn is_mcp(entry: &str) -> bool {
    entry.starts_with("mcp__")
}

fn tool_named(name: &str, flag: &str) -> Result<ToolName> {
    match crate::tool_table::lookup(name) {
        Some(tool) => Ok(tool),
        None => bail!("unknown tool in {flag}: {name}"),
    }
}
