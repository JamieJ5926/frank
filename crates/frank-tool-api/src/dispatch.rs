//! The tool gate: one filter every built-in tool listing and call passes.
//!
//! Source: old Frank b134a9536 `crates/frank_registry/src/lib.rs` (the gate checked in both
//! `advertised` and `execute`) and `crates/frank_tools/src/lib.rs:497-535` (`ToolAllowlist` with
//! deny beating allow). Reshaped: the gate is one `ToolFilter` over `ToolName`, and every denial
//! names the list that refused it.

use std::sync::Arc;

use anyhow::{Result, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::JsonObject;
use tokio_util::sync::CancellationToken;

use frank_types::ToolName;

/// The built-in tool table the gate reads: `lookup` maps a name a run spells to the built-in it
/// names (`None` for a name no built-in carries), and `read_only` says whether a built-in only reads.
#[derive(Debug, Clone, Copy)]
pub struct Catalog {
    pub lookup: fn(&str) -> Option<ToolName>,
    pub read_only: fn(ToolName) -> bool,
}

/// The `--allow` policy for one run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolAllow {
    /// Every tool the run selected.
    #[default]
    All,
    /// The read-only tools only: `read`, `grep`, `find` and `ls`.
    ReadOnly,
    /// No tool at all.
    None,
    /// Exactly these built-in tools, named on the command line as `--allow read,grep`.
    Only(Vec<ToolName>),
}

impl ToolAllow {
    /// The named policies, which are also what `tools.allow` may hold.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "all" => Some(Self::All),
            "read-only" => Some(Self::ReadOnly),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    /// A named policy, or a comma list of built-in tool names.
    pub fn parse(spec: &str, catalog: Catalog) -> Result<Self, String> {
        if let Some(policy) = Self::from_name(spec) {
            return Ok(policy);
        }
        let mut names = Vec::new();
        for item in spec.split(',').map(str::trim) {
            match (catalog.lookup)(item) {
                Some(name) => names.push(name),
                None => {
                    return Err(format!(
                        "unknown tool policy '{item}'; valid values: all, read-only, none, or a comma list of built-in tool names"
                    ));
                }
            }
        }
        Ok(Self::Only(names))
    }
}

/// Why the gate refuses a built-in: the deny list names it.
pub const DENIED_BY_DENY_LIST: &str = "tool denied by the deny list (tools.deny)";

/// Why the gate refuses a built-in: the allow policy does not grant it.
pub const NOT_ALLOWED: &str = "tool not in the allowed tools (tools.allow or --allow)";

/// The line for one tool name refused for `reason`.
pub fn denied(reason: &str, name: &str) -> String {
    format!("{reason}: {name}")
}

/// Whether `name` matches `pattern`, where each `*` matches any run of characters and every other
/// character matches itself (pi's `--tools` and `--exclude-tools` patterns).
pub fn glob_matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let mut middle: Vec<&str> = parts.collect();
    let Some(last) = middle.pop() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// The one gate a run's tools pass: the `--allow` policy, the per-tool deny list, the `--tools`
/// and `--exclude-tools` entries that reach MCP tools, and the settings' defaults behind them. Deny
/// beats allow.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolFilter {
    allow: ToolAllow,
    deny: Vec<String>,
    /// `--tools` entries; an empty list filters nothing.
    tools: Vec<String>,
    /// `--exclude-tools` entries, each an exact name or a `*` glob.
    exclude_tools: Vec<String>,
}

impl ToolFilter {
    pub fn new(allow: ToolAllow, deny: Vec<String>) -> Self {
        Self {
            allow,
            deny,
            tools: Vec::new(),
            exclude_tools: Vec::new(),
        }
    }

    /// The filter `tools.allow`, `tools.deny` and the command line build. `--allow` wins over
    /// `tools.allow`; the deny list applies under every policy. `tools` and `exclude_tools` are the
    /// run's `--tools` and `--exclude-tools` entries. A deny name no tool carries matches nothing.
    pub fn from_settings(
        allow: &str,
        deny: &[String],
        override_allow: Option<ToolAllow>,
        tools: &[String],
        exclude_tools: &[String],
    ) -> Result<Self> {
        let configured = match ToolAllow::from_name(allow) {
            Some(policy) => policy,
            None => bail!("tools.allow must be all, read-only or none: {allow}"),
        };
        Ok(Self {
            tools: tools.to_vec(),
            exclude_tools: exclude_tools.to_vec(),
            ..Self::new(override_allow.unwrap_or(configured), deny.to_vec())
        })
    }

    pub fn allow(&self) -> &ToolAllow {
        &self.allow
    }

    /// Whether `name` runs and is listed under this filter.
    pub fn allows(&self, name: ToolName, catalog: Catalog) -> bool {
        self.refusal(name, catalog).is_none()
    }

    /// Why this filter refuses `name`, `None` when it admits it. The deny list is read first.
    pub fn refusal(&self, name: ToolName, catalog: Catalog) -> Option<&'static str> {
        if self.deny.iter().any(|denied| denied == name.as_str()) {
            return Some(DENIED_BY_DENY_LIST);
        }
        let granted = match &self.allow {
            ToolAllow::All => true,
            ToolAllow::ReadOnly => (catalog.read_only)(name),
            ToolAllow::None => false,
            ToolAllow::Only(names) => names.contains(&name),
        };
        (!granted).then_some(NOT_ALLOWED)
    }

    /// Whether an injected tool runs and is listed. Only an `all` run keeps one: a read-only run
    /// cannot tell whether an injected tool mutates, so it fails closed. `--tools` and
    /// `--exclude-tools` also bound injected tools as pi reads them (agent-session.ts
    /// `_isAllowedTool`). A `--tools` list of names and globs is an allowlist: a non-MCP tool must
    /// match an entry. A list with an `mcp__` entry keeps only the MCP tools it matches; a list
    /// with no `mcp__` entry keeps the MCP tools. A `+name`/`-name` modifier list bounds neither.
    pub fn allows_injected(&self, name: &str) -> bool {
        if self.deny.iter().any(|denied| denied == name)
            || self
                .exclude_tools
                .iter()
                .any(|pattern| glob_matches(pattern, name))
        {
            return false;
        }
        if !matches!(self.allow, ToolAllow::All) {
            return false;
        }
        let allowlist = self
            .tools
            .iter()
            .any(|entry| !entry.starts_with(['+', '-']));
        if !name.starts_with("mcp__") {
            return !allowlist || self.tools.iter().any(|entry| glob_matches(entry, name));
        }
        let filters_mcp = self.tools.iter().any(|entry| entry.starts_with("mcp__"));
        if !filters_mcp {
            return true;
        }
        self.tools
            .iter()
            .any(|entry| entry.starts_with("mcp__") && glob_matches(entry, name))
    }

    /// The names this filter admits, in the order given: deny list and allow policy both applied.
    /// The run lists exactly these to the model, so a denied tool is never offered.
    pub fn apply(&self, names: &[ToolName], catalog: Catalog) -> Vec<ToolName> {
        names
            .iter()
            .copied()
            .filter(|name| self.allows(*name, catalog))
            .collect()
    }

    /// Drops the tools a run offers beyond the built-ins, MCP direct tools and extension grants,
    /// that this gate denies. None of them says whether it mutates, so a read-only or `none` run
    /// offers none of them.
    pub fn retain_injected(&self, tools: &mut Vec<Box<dyn AgentTool>>) {
        tools.retain(|tool| self.allows_injected(&tool.definition().name));
    }

    /// One `DeniedTool` per built-in this gate denies, for the agent to hold beside its offered
    /// tools.
    pub fn refusals(&self, known: &[ToolName], catalog: Catalog) -> Vec<Box<dyn AgentTool>> {
        known
            .iter()
            .copied()
            .filter_map(|name| {
                let reason = self.refusal(name, catalog)?;
                Some(Box::new(DeniedTool::new(reason, name.as_str())) as Box<dyn AgentTool>)
            })
            .collect()
    }
}

/// A built-in tool definition behind the run's gate. The listing is filtered through `apply`
/// before this wrapper exists; the wrapper re-checks each call, so a name that was listed can
/// still be denied by the time it runs, which is the old registry's `execute` rule.
pub struct GatedTool {
    inner: Box<dyn AgentTool>,
    filter: Arc<ToolFilter>,
    catalog: Catalog,
}

impl GatedTool {
    pub fn new(inner: Box<dyn AgentTool>, filter: Arc<ToolFilter>, catalog: Catalog) -> Self {
        Self {
            inner,
            filter,
            catalog,
        }
    }
}

impl GatedTool {
    /// Whether this gate admits the name the wrapped tool carries. A refused call gets the gate's
    /// denial line instead of the tool's work.
    fn admitted(&self) -> Result<(), String> {
        let name = self.inner.definition().name.clone();
        // A name no built-in carries was granted by no policy.
        let reason = match (self.catalog.lookup)(&name) {
            Some(built_in) => self.filter.refusal(built_in, self.catalog),
            None => Some(NOT_ALLOWED),
        };
        match reason {
            Some(reason) => Err(denied(reason, &name)),
            None => Ok(()),
        }
    }
}

impl AgentTool for GatedTool {
    fn definition(&self) -> &frank_types::Tool {
        self.inner.definition()
    }

    fn offered_definition(&self) -> &frank_types::Tool {
        self.inner.offered_definition()
    }

    fn offered(&self) -> bool {
        self.inner.offered()
    }

    fn joins_offer(&self) -> bool {
        self.inner.joins_offer()
    }

    fn prepare_arguments(&self, args: JsonObject) -> JsonObject {
        self.inner.prepare_arguments(args)
    }

    fn is_concurrency_safe(&self, arguments: &JsonObject) -> bool {
        self.inner.is_concurrency_safe(arguments)
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        self.inner.timeout()
    }

    fn interruptible(&self, arguments: &JsonObject) -> bool {
        self.inner.interruptible(arguments)
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        if let Err(refusal) = self.admitted() {
            return Box::pin(async move { Ok(AgentToolResult::error(refusal)) });
        }
        self.inner.execute(call_id, args, cancel, on_update)
    }

    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        if let Err(refusal) = self.admitted() {
            return Box::pin(async move { Ok(AgentToolResult::error(refusal)) });
        }
        self.inner.execute_with(call_id, args, signals, on_update)
    }
}

/// A built-in the run's gate denies. The model is never offered it, and a call that names it
/// anyway gets the gate's denial line instead of `not found`.
pub struct DeniedTool {
    definition: frank_types::Tool,
    reason: &'static str,
}

impl DeniedTool {
    fn new(reason: &'static str, name: &str) -> Self {
        Self {
            reason,
            definition: frank_types::Tool {
                name: name.to_owned(),
                description: String::new(),
                parameters: serde_json::json!({"type": "object"}),
            },
        }
    }
}

impl AgentTool for DeniedTool {
    fn definition(&self) -> &frank_types::Tool {
        &self.definition
    }

    fn offered(&self) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        _args: &'a JsonObject,
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        let line = denied(self.reason, &self.definition.name);
        Box::pin(async move { Ok(AgentToolResult::error(line)) })
    }
}

