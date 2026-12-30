//! `fr://` tool devices: a tool the run lists in its prompt but does not send a schema for.
//!
//! The request carries a schema for every offered tool, so a rarely used tool's schema is paid for
//! on every request. A device is listed in the prompt with its one-line summary and nothing else.
//! Its full docs and schema come from `read fr://<name>`, and it runs when `write` gets a
//! `fr://<name>` path with the arguments as a JSON object in `content`. The loop keeps the same
//! tool under its own name, so a direct call still runs with no round trip.
//!
//! Outside a lane, `load_tools` can put a device's schema into the next request. A lane's tools list
//! never changes mid-session, so there a load only returns the docs.
//!
//! Source: a reference harness's xdev.ts (the `read`/`write`
//! transport, the top-level pins, and the docs render).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result};
use frank_tool_api::prefix::{LEGACY_PREFIX, URL_PREFIX};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, Tool};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// `path` with the legacy prefix replaced by `URL_PREFIX`. Pure: readers of a path (an ask check,
/// a card's touched list, a replayed transcript) use this, so they never count a use.
pub fn resolve(path: &str) -> Cow<'_, str> {
    match path.strip_prefix(LEGACY_PREFIX) {
        Some(rest) => Cow::Owned(format!("{URL_PREFIX}{rest}")),
        None => Cow::Borrowed(path),
    }
}

/// `resolve` for a call that runs a device: a legacy path counts one warning per use. `warn`
/// receives that warning when the caller has a sink for it; with no sink the warning goes to stderr,
/// as the old tree's `emit_warning` did.
pub fn canonical<'a>(path: &'a str, warn: Option<&dyn Fn(&str)>) -> Cow<'a, str> {
    if path.starts_with(LEGACY_PREFIX) {
        let message = format!(
            "frank: the legacy tool-device prefix `{LEGACY_PREFIX}` was used in `{path}`; it resolves as `{URL_PREFIX}`"
        );
        match warn {
            Some(warn) => warn(&message),
            None => eprintln!("{message}"),
        }
    }
    resolve(path)
}

/// Tools that carry the transport itself and so can never be a device: `read` lists a device and
/// `write` runs one, and demoting either leaves every device unreachable.
pub const TRANSPORT: &[&str] = &["read", "write"];

/// One device-backed tool: the tool a direct call runs, and the summary the catalog lists.
pub struct DeviceTool {
    tool: Box<dyn AgentTool>,
    summary: String,
    /// Set by `load_tools` outside a lane: from the next request on the tool's schema is offered like
    /// any eager tool's.
    loaded: std::cell::Cell<bool>,
}

impl DeviceTool {
    pub fn new(tool: Box<dyn AgentTool>, summary: String) -> Self {
        Self {
            tool,
            summary,
            loaded: std::cell::Cell::new(false),
        }
    }

    pub fn name(&self) -> &str {
        self.tool.definition().name.as_str()
    }

    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// The tool's own definition, which is what a request would have carried.
    pub fn definition(&self) -> &Tool {
        self.tool.definition()
    }

    /// The docs `read fr://<name>` returns: what the tool is for, its schema, and how to run it.
    pub fn docs(&self) -> String {
        let Tool {
            name,
            description,
            parameters,
        } = self.definition();
        let schema =
            serde_json::to_string_pretty(parameters).unwrap_or_else(|_| parameters.to_string());
        format!(
            "# {name}\n\n{description}\n\n## Arguments\n\n```json\n{schema}\n```\n\nRun it with `write`: path `{URL_PREFIX}{name}`, content the arguments as a JSON object. A direct call to `{name}` works too."
        )
    }

    /// Whether `content` asks for the docs instead of a run: empty, `?`, or `help`.
    pub fn wants_docs(content: &str) -> bool {
        matches!(
            content.trim().to_ascii_lowercase().as_str(),
            "" | "?" | "help"
        )
    }

    /// Runs the tool on `content`, which is its arguments as a JSON object.
    pub async fn run<'a>(
        &'a self,
        call_id: &'a str,
        content: &'a str,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> Result<AgentToolResult> {
        let parsed: Value = serde_json::from_str(content).with_context(|| {
            format!(
                "{URL_PREFIX}{} expects its arguments as a JSON object in `content`",
                self.name()
            )
        })?;
        let args = parsed
            .as_object()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{URL_PREFIX}{} content must be a JSON object, got {}",
                    self.name(),
                    match parsed {
                        Value::Array(_) => "an array",
                        Value::Null => "null",
                        _ => "a non-object value",
                    }
                )
            })?
            .clone();
        let prepared = self.tool.prepare_arguments(args);
        self.tool
            .execute_with(call_id, &prepared, signals, on_update)
            .await
    }
}

/// The devices one run mounted, by name. Built empty, then filled once the run's definitions are
/// known, so `read` and `write` can hold the same table every other tool is mounted into.
#[derive(Default)]
pub struct Devices {
    map: RefCell<BTreeMap<String, Rc<DeviceTool>>>,
    /// `None` outside a lane. In a lane, the tool names whose schemas the session's stored tools
    /// list already carries, which must go on being sent.
    lane: RefCell<Option<BTreeSet<String>>>,
}

impl Devices {
    pub fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    /// Marks these devices as a lane's. `sent` is empty for a new lane; never call it for a root.
    pub fn set_lane(&self, sent: BTreeSet<String>) {
        *self.lane.borrow_mut() = Some(sent);
    }

    pub fn is_lane(&self) -> bool {
        self.lane.borrow().is_some()
    }

    /// The names to defer: `lazy`, plus `lane_lazy` in a lane. A lane never defers a name whose
    /// schema the session has already sent, whichever list holds it, so its tools list stays put.
    pub fn deferred(&self, lazy: &[String], lane_lazy: &[String]) -> Vec<String> {
        let lane = self.lane.borrow();
        let Some(sent) = lane.as_ref() else {
            return lazy.to_vec();
        };
        let mut deferred: Vec<String> = Vec::with_capacity(lazy.len() + lane_lazy.len());
        for name in lazy.iter().chain(lane_lazy) {
            if !deferred.contains(name) && !sent.contains(name) {
                deferred.push(name.clone());
            }
        }
        deferred
    }

    /// Whether to leave `load_tools` out: a lane whose stored list does not already carry it, since a
    /// load there adds no schema.
    pub fn drops_loader(&self) -> bool {
        self.lane
            .borrow()
            .as_ref()
            .is_some_and(|sent| !sent.contains(crate::load_tools::NAME))
    }

    /// Whether a prefix entry of `lazy` (`mcp__`, `mcp__<server>__`) defers `name`. Lanes only, and
    /// never a name whose schema the session has already sent.
    fn prefix_defers(&self, lazy: &[String], name: &str) -> bool {
        self.lane.borrow().as_ref().is_some_and(|sent| {
            !sent.contains(name)
                && lazy.iter().any(|entry| {
                    entry.starts_with("mcp__")
                        && entry.ends_with("__")
                        && name.starts_with(entry.as_str())
                })
        })
    }

    pub fn insert(&self, device: Rc<DeviceTool>) {
        self.map
            .borrow_mut()
            .insert(device.name().to_owned(), device);
    }

    pub fn get(&self, name: &str) -> Option<Rc<DeviceTool>> {
        self.map.borrow().get(name).cloned()
    }

    /// The mounted names, in the order the run lists them.
    pub fn names(&self) -> Vec<String> {
        self.map.borrow().keys().cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.map.borrow().is_empty()
    }

    /// Loads the named devices: their schemas are offered from the next request on, except in a lane,
    /// where nothing is loaded. Returns the names a device carries and the names none does.
    pub fn load(&self, names: &[String]) -> (Vec<String>, Vec<String>) {
        let map = self.map.borrow();
        let mut loaded = Vec::new();
        let mut unknown = Vec::new();
        for name in names {
            match map.get(name) {
                Some(device) => {
                    if !self.is_lane() {
                        device.loaded.set(true);
                    }
                    loaded.push(name.clone());
                }
                None => unknown.push(name.clone()),
            }
        }
        (loaded, unknown)
    }

    /// The mounted devices whose schema is loaded, by name.
    pub fn loaded_names(&self) -> BTreeSet<String> {
        self.map
            .borrow()
            .iter()
            .filter(|(_, device)| device.loaded.get())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Loads the devices `prev` had loaded that this map mounts too. A rebuild of every tool calls it
    /// after its last mount; a name the rebuild does not mount is dropped.
    pub fn restore_loaded(&self, prev: &Devices) {
        let map = self.map.borrow();
        for name in prev.loaded_names() {
            if let Some(device) = map.get(&name) {
                device.loaded.set(true);
            }
        }
    }

    /// `restore_loaded` for a swap that rebuilds only the tools named in `rebuilt`: a device of
    /// `prev` this map lacks and the swap does not rebuild (an extension or MCP device) is still held
    /// by the agent, so it is kept here with its loaded state.
    pub fn carry_from(&self, prev: &Devices, rebuilt: &[&str]) {
        self.restore_loaded(prev);
        let mut map = self.map.borrow_mut();
        for (name, device) in prev.map.borrow().iter() {
            if !map.contains_key(name) && !rebuilt.contains(&name.as_str()) {
                map.insert(name.clone(), Rc::clone(device));
            }
        }
    }

    /// The answer to a call that names a device this run did not mount.
    pub fn refusal(&self, name: &str) -> String {
        let names = self.names();
        format!(
            "no tool device `{name}`. Mounted: {}",
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.join(", ")
            }
        )
    }

    /// The catalog `read fr://` returns: one line per device and the two calls that reach it.
    pub fn listing(&self) -> String {
        let map = self.map.borrow();
        if map.is_empty() {
            return "No tool devices are mounted. Every tool this run lists carries its own schema."
                .to_owned();
        }
        let lines: Vec<String> = map
            .values()
            .map(|device| format!("- {}: {}", device.name(), device.summary()))
            .collect();
        format!(
            "{}\n\n`read {URL_PREFIX}<name>` gives one tool's docs and schema. `write` a `{URL_PREFIX}<name>` path with the arguments as a JSON object in `content` runs it.",
            lines.join("\n")
        )
    }
}

/// The loop's handle on a device: a direct call reaches the tool, the request never carries it.
struct DeviceRef(Rc<DeviceTool>);

impl AgentTool for DeviceRef {
    fn definition(&self) -> &Tool {
        self.0.definition()
    }

    fn offered(&self) -> bool {
        self.0.loaded.get()
    }

    fn joins_offer(&self) -> bool {
        true
    }

    fn prepare_arguments(&self, args: JsonObject) -> JsonObject {
        self.0.tool.prepare_arguments(args)
    }

    fn is_concurrency_safe(&self, arguments: &JsonObject) -> bool {
        self.0.tool.is_concurrency_safe(arguments)
    }

    fn timeout(&self) -> Option<Duration> {
        self.0.tool.timeout()
    }

    fn interruptible(&self, arguments: &JsonObject) -> bool {
        self.0.tool.interruptible(arguments)
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        self.0.tool.execute(call_id, args, cancel, on_update)
    }

    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        self.0.tool.execute_with(call_id, args, signals, on_update)
    }
}

/// `definition` as a device: its tool is mounted in `devices` and the run keeps a handle that is
/// never offered to the model.
pub fn mount(
    definition: frank_tool_api::api::ToolDefinition,
    devices: &Rc<Devices>,
) -> frank_tool_api::api::ToolDefinition {
    let summary = definition
        .prompt_snippet
        .map(str::to_owned)
        .or_else(|| {
            definition
                .tool
                .definition()
                .description
                .lines()
                .next()
                .map(str::to_owned)
        })
        .unwrap_or_else(|| definition.tool.definition().name.clone());
    let device = Rc::new(DeviceTool::new(definition.tool, summary));
    devices.insert(Rc::clone(&device));
    frank_tool_api::api::ToolDefinition {
        tool: Box::new(DeviceRef(device)),
        ..definition
    }
}

/// The injected tools one run was granted, mounted as devices when `tools.lazy` names them and
/// the run carries `write`. A mounted tool keeps its direct call (`DeviceRef` delegates) and is
/// offered only once `load_tools` loads it, so the request carries no schema for it until then. A
/// tool that is not offered (a denied tool's stub) stays as it is, so a load never offers it. Returns the tools and the
/// `- <name> (device): <summary>` prompt lines in mount order; a lazy name no granted tool
/// carries does nothing, so a default entry for an extension that is not running is not an
/// error. A lane also defers every tool a `mcp__` prefix entry of `lazy` matches. `write` is
/// required because it runs a `fr://` device and `load_tools` is registered only beside it.
pub fn mount_lazy(
    tools: Vec<Box<dyn AgentTool>>,
    lazy: &[String],
    devices: &Rc<Devices>,
    write_present: bool,
) -> (Vec<Box<dyn AgentTool>>, Vec<String>) {
    if !write_present {
        return (tools, Vec::new());
    }
    let mut kept = Vec::with_capacity(tools.len());
    let mut lines = Vec::new();
    for tool in tools {
        let name = tool.definition().name.clone();
        if tool.offered()
            && !TRANSPORT.contains(&name.as_str())
            && (lazy.contains(&name) || devices.prefix_defers(lazy, &name))
        {
            let summary = tool
                .definition()
                .description
                .lines()
                .next()
                .unwrap_or(&name)
                .to_owned();
            let device = Rc::new(DeviceTool::new(tool, summary.clone()));
            devices.insert(Rc::clone(&device));
            lines.push(format!("- {name} (device): {summary}"));
            kept.push(Box::new(DeviceRef(device)) as Box<dyn AgentTool>);
        } else {
            kept.push(tool);
        }
    }
    (kept, lines)
}

