//! The extension host: the registry of connected extensions, their tools and commands, the remote
//! hooks they answer, and the bundled pieces Frank ships (the TypeScript host, the eval kernels
//! and the browser piece).
//!
//! Source: Extension Wire Contract, sections 3, 5 and 7.

use frank_settings::browser::BrowserSettings;
use frank_settings::mcp::McpSettings;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::{Rc, Weak as RcWeak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use frank_agent::hooks::command::{HookRunner, find_hook_runner};
use frank_agent::hooks::{
    CallHooks, Hooks, PromptVerdict, RequestHooks, RequestVerdict, SessionHooks, StopHooks,
    StopVerdict, StopView,
};
use frank_agent::safety_gate::{PermissionEffect, PermissionRequestHook};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_ext_wire::ext::{
    COMMAND, CommandReply, CommandRequest, CommandSpec, EVENT, EventName, ExtCaps, ExtTab,
    ResourceRoots, SessionEvent, TAB_ID_MAX, TOOLS_CALL, TOOLS_CONCURRENCY, tab_id_ok,
};
use frank_types::hook::{
    ContextInput, ContextWithSystemInput, HookEvent, HookInput, HookOutput, SessionEndInput,
    SessionStartInput, StopInput, UserPromptSubmitInput,
};
use frank_panel_wire::LoadedExtensionView;
use frank_ext_wire::rpc::{INVALID_PARAMS, METHOD_NOT_FOUND, RpcError, UNKNOWN_SESSION};
use frank_types::{
    AgentEvent, AssistantMessage, JsonObject, Message, Tool, UserMessage, UserMessageContent,
};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio_util::sync::CancellationToken;

use self::eval::{EvalTool, KernelEntry, eval_definition};
use self::mcp_tool::PendingSlot;
use frank_tool_trait::types::CallSignals;
pub use self::hooks::RemoteHooks;
use self::hooks::{PermissionHooks, remote_hooks};
use self::mcp_tool::{ext_definition, ext_tool, ext_tool_with_pending};
pub use self::kernel_wrap::{KernelWrap, python_command};
pub use self::plan::StartedPieces;
use self::kernel_wrap::{KernelGap, kernel_command, lazy_kernels};
use self::plan::{Stage, connect_prepared, prepare_kernel, stage};
use frank_config::app::{AppDoc, McpConfig};
use frank_mcp::mcp::client::{self, CallFailure, CallPolicy, McpClient, RestartNotice, ServerRequest};
use frank_mcp::mcp::config::{
    ExtScope, FrankRow, LoadedMcpConfig, McpExposure, McpServerConfig, McpTransport, OnFailure,
    resolve_env,
};
use frank_mcp::mcp::reload::{RowDiff, RowKey, RunningRow};
use frank_mcp::mcp::{Connected, Live, Unconnected, lock};
use frank_settings::{
    Group, Settings,
    eval::{EvalSettings, ExtensionsSettings},
    hooks::HooksSettings,
};
use frank_mcp::supervisor::ChildrenConfig;
use frank_mcp::supervisor::{Binary, ChildKey, ChildSpec, Scope, SupervisorHandle};
use frank_fs::path_utils::expand_tilde;

mod eval;
mod hooks;
mod kernel_wrap;
pub mod mcp_tool;
pub mod plan;

/// The grant and `frank.tools` value that match every tool.
const WILDCARD: &str = "*";

/// The pieces Frank ships and stages from its own assets. They are never written as `mcp.json`
/// rows, and each is switched by a setting (Q5 for Bun, Q8 for eval, `browser.enabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Bundled {
    /// The TypeScript extension host, which runs on Bun (Q5).
    TsHost,
    /// The Python evaluation kernel (Q8).
    PyEval,
    /// The JavaScript evaluation kernel (Q8).
    JsEval,
    Browser,
}

impl Bundled {
    fn name(self) -> &'static str {
        match self {
            Bundled::TsHost => "ts",
            Bundled::PyEval => "python",
            Bundled::JsEval => "js",
            Bundled::Browser => "browser",
        }
    }
}

/// Whether `extension` is the bundled JavaScript evaluation kernel, not a configured row that
/// happens to be named `js`.
pub fn is_bundled_js_eval(extension: &Extension) -> bool {
    matches!(extension.origin, Origin::Piece) && extension.name.as_ref() == Bundled::JsEval.name()
}

/// Serializes the calls of one kernel, one cell at a time.
#[derive(Clone)]
pub struct KernelLease(pub Arc<AsyncMutex<()>>);

/// A connected extension, plain or bundled, with the frank capability it answered at handshake.
pub struct Extension {
    pub name: Arc<str>,
    pub caps: ExtCaps,
    pub client: Arc<McpClient>,
    pub row: FrankRow,
    /// The row's launch command, or its URL for an HTTP row: where its hooks run.
    pub file: String,
    /// Whether `file` is an HTTP endpoint rather than a program.
    pub http: bool,
    pub lease: Option<KernelLease>,
    /// The policy of a tool call to this extension.
    pub call: CallPolicy,
    /// The timeout of a command to this extension. `None` means the command has no timeout.
    pub command_timeout: Option<Duration>,
    /// Events this row missed because its queue was full or closed. `take_warnings` reports the
    /// running count.
    dropped_events: AtomicU64,
    /// The count `take_warnings` last reported, so a drain with no new misses adds no line.
    reported_events: AtomicU64,
    /// Where the extension came from. Only a row is restarted by `reload`.
    origin: Origin,
}

/// One tool an extension offers to the agent under a Frank name.
#[derive(Clone)]
pub struct ExtTool {
    pub name: Arc<str>,
    pub ext: Arc<str>,
    pub remote: String,
    pub definition: Tool,
}

/// What a session receives from the registry: a request to answer, or an extension that restarted.
#[derive(Debug)]
pub enum Pump {
    Request(ServerRequest),
    Restarted(Arc<str>),
}

/// What `Registry::open` needs from the running Frank.
pub struct RegistryEnv<'a> {
    pub root_session_id: &'a str,
    pub agent_dir: &'a Path,
    /// The running daemon's socket path, given to eval kernels as FRANK_DAEMON_SOCKET so their frank verbs reach the daemon (an earlier issue).
    pub daemon_socket: Option<&'a Path>,
    /// The `[bash]` spill directory, where an extension's spilled results go and `read` opens them.
    pub spill_dir: &'a Path,
    pub cwd: &'a Path,
    pub supervisor: Arc<SupervisorHandle>,
    pub app: &'a AppDoc,
    /// The `[mcp]` settings group: the response and discovery-output caps of MCP servers.
    pub caps: &'a McpSettings,
    pub children: &'a ChildrenConfig,
    /// Whether the project's config is trusted. Relative `tsRoots` resolve against `cwd` only then.
    pub trusted: bool,
    /// Whether the servers were kept from the session before: nothing is tried again, so a row that
    /// failed is listed without a warning.
    pub kept_servers: bool,
    /// The extension tools this session's agent is granted, as `extensionTools` or
    /// `defaultExtensionTools` names them. A bundled piece whose tools none of them reaches starts
    /// nothing, so a lane whose seat grants no extension tool runs no sidecar for one.
    pub grants: &'a [String],
    /// The sandbox wrap of this session's eval kernels: `None` runs them unwrapped, as the root
    /// chat's always do. An `Err` is the reason the wrap could not be built: each kernel fails with it.
    pub kernel_wrap: Option<&'a Result<KernelWrap, String>>,
}

type Routes = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<Pump>>>>;
type Warnings = Arc<Mutex<Vec<String>>>;

/// A list `reload` replaces whole. A reader takes a snapshot, so a reload never changes a list
/// under it.
pub struct Swap<T>(RefCell<Rc<[T]>>);

impl<T> Swap<T> {
    fn new(items: Vec<T>) -> Self {
        Self(RefCell::new(items.into()))
    }

    fn store(&self, items: Vec<T>) {
        *self.0.borrow_mut() = items.into();
    }

    fn snapshot(&self) -> Rc<[T]> {
        Rc::clone(&self.0.borrow())
    }
}

impl<T: Clone> Swap<T> {
    pub fn iter(&self) -> SwapIter<T> {
        SwapIter {
            items: self.snapshot(),
            next: 0,
        }
    }
}

impl<T: Clone> IntoIterator for &Swap<T> {
    type Item = T;
    type IntoIter = SwapIter<T>;

    fn into_iter(self) -> SwapIter<T> {
        self.iter()
    }
}

pub struct SwapIter<T> {
    items: Rc<[T]>,
    next: usize,
}

impl<T: Clone> Iterator for SwapIter<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        let item = self.items.get(self.next)?.clone();
        self.next += 1;
        Some(item)
    }
}

/// Where an extension came from. `reload` restarts a row from its config and leaves a piece alone.
enum Origin {
    Row(Box<McpServerConfig>),
    Piece,
}

/// What `reload` needs to start a row the way `open` did.
struct ConnectEnv {
    supervisor: Arc<SupervisorHandle>,
    root_session_id: String,
    mcp: McpConfig,
    caps: McpSettings,
    children: ChildrenConfig,
    cwd: PathBuf,
    /// Whether the project's config is trusted. A kernel's relative interpreter lookup resolves
    /// against `cwd` only then.
    trusted: bool,
    /// `loop.maxParallelToolCalls`, which an eval kernel's `frank.tools` batch is capped at.
    max_parallel_tool_calls: usize,
    /// The sandbox wrap an eval kernel's command runs under, see [`KernelWrap`].
    kernel_wrap: Option<std::result::Result<KernelWrap, String>>,
    /// `bash.withholdEnv`, whose matches an eval kernel does not inherit.
    withhold_env: Mutex<Vec<String>>,
    /// `bash.buildShims`, the build-shim directory an eval kernel's env leads with, `~` unexpanded. Empty means off.
    build_shims: Mutex<String>,
    /// `app.agentDirEnv`, the agent-directory variable an eval kernel does not inherit. Empty means none.
    agent_dir_env: String,
    daemon_socket: Option<PathBuf>,
    /// The servers' list of rows that did not start, which `reload` replaces.
    unconnected: Unconnected,
    /// The servers' list of connected rows, where `reload` replaces the frank rows it changes.
    live: Live,
}

impl ConnectEnv {
    fn new(env: &RegistryEnv<'_>, settings: &Settings) -> ConnectEnv {
        ConnectEnv {
            supervisor: env.supervisor.clone(),
            root_session_id: env.root_session_id.to_owned(),
            mcp: env.app.mcp.clone(),
            caps: env.caps.clone(),
            children: *env.children,
            cwd: env.cwd.to_path_buf(),
            trusted: env.trusted,
            max_parallel_tool_calls: settings
                .get::<frank_settings::loop_settings::LoopSettings>()
                .max_parallel_tool_calls,
            kernel_wrap: env.kernel_wrap.cloned(),
            withhold_env: Mutex::new(
                settings
                    .get::<frank_settings::bash::BashSettings>()
                    .withhold_env
                    .clone(),
            ),
            build_shims: Mutex::new(
                settings
                    .get::<frank_settings::bash::BashSettings>()
                    .build_shims
                    .clone(),
            ),
            agent_dir_env: env.app.agent_dir_env.clone(),
            daemon_socket: env.daemon_socket.map(Path::to_path_buf),
            unconnected: Unconnected::default(),
            live: Live::default(),
        }
    }
}

/// The extensions of a session tree: their tools, commands and hooks.
pub struct Registry {
    pub extensions: Swap<Arc<Extension>>,
    pub tools: Swap<Arc<ExtTool>>,
    /// The extension commands of the tree, settled against the built-in names by `resolve_commands`.
    commands: RefCell<Vec<(Arc<str>, CommandSpec)>>,
    builtin_commands: RefCell<Vec<String>>,
    /// The tool names a built-in or plain MCP tool took, kept so a reload drops those tools too.
    reserved: RefCell<Vec<String>>,
    connect: Option<ConnectEnv>,
    /// The bundled kernels settings enable and the agent's grants reach. Their children start on
    /// the first `eval` call for their language, not at session build, so a session that never
    /// runs a cell starts no kernel (an earlier issue).
    lazy_kernels: Vec<Bundled>,
    /// Serializes kernel starts: two first calls for one language must not spawn two children.
    kernel_start: AsyncMutex<()>,
    /// The parked result of a steered kernel cell, one slot per kernel, shared by every tool
    /// instance the registry builds for it so the result is delivered exactly once.
    pending_kernels: Mutex<HashMap<String, PendingSlot>>,
    /// The eval settings at open, which name the interpreters and cell policies a lazy kernel
    /// starts with.
    eval: EvalSettings,
    /// This registry's own handle, so the `eval` tool can reach `run_kernel_cell` on its first
    /// call. `Rc::new_cyclic` fills it.
    self_handle: RcWeak<Registry>,
    pub(crate) hook_timeout: Duration,
    /// The most stdout one command hook may print, `hooks.outputMaxBytes`.
    pub(crate) hook_max_output_bytes: usize,
    /// How often a command hook checks whether its child exited, `hooks.pollMs`.
    pub(crate) hook_poll: Duration,
    bun: String,
    output_max_bytes: usize,
    /// Scratch directory truncated MCP text is spilled into. Never `temp_dir`.
    spill_dir: PathBuf,
    tool_name_max_length: usize,
    routes: Routes,
    warnings: Warnings,
    /// The bad tabs already warned about, keyed by extension name and declared id, so a publish
    /// that asks for the tabs again adds no line.
    warned_tabs: RefCell<HashSet<(String, String)>>,
    /// Rows whose start failed at `open` or since the last reload, drawn as `failed:` rows in the
    /// panel.
    failed_rows: RefCell<Vec<LoadedExtensionView>>,
    stage: RefCell<Option<Arc<Stage>>>,
    /// The granted tools whose bundled piece was skipped only because Bun is not installed, with the
    /// line a call to each answers. See `StartedPieces::skipped`.
    bun_skipped: Vec<(&'static str, &'static str)>,
}

/// The reason a hook or command did not answer with a valid output.
enum Miss {
    Timeout(u128),
    Failure(String),
}

impl From<CallFailure> for Miss {
    fn from(failure: CallFailure) -> Self {
        match failure {
            CallFailure::TimedOut(limit) => Miss::Timeout(limit.as_millis()),
            CallFailure::Cancelled { .. } => Miss::Failure("cancelled".to_owned()),
            CallFailure::Failed(message) => Miss::Failure(message),
        }
    }
}

impl Registry {
    /// Connects the extensions of `configured` (frank rows, in row order) and the bundled pieces
    /// that settings enable, and names their tools and commands. Failures are warnings, drained by
    /// `take_warnings`. `unconnected` names each frank row that did not connect and why; it and a
    /// connected row that is refused here are drawn as `failed:` rows, as `reload` draws them.
    /// `reload` writes the rows it could not start to `servers_unconnected`, and the rows it runs to
    /// `servers_live`.
    pub async fn open(
        configured: &[Connected],
        unconnected: &[(String, String)],
        servers_unconnected: Unconnected,
        servers_live: Live,
        settings: &Settings,
        env: RegistryEnv<'_>,
    ) -> Rc<Registry> {
        let eval = settings.get::<EvalSettings>().clone();
        let warnings: Warnings = Warnings::default();
        let lazy_kernels =
            lazy_kernels(settings, &eval, env.grants, env.cwd, env.trusted, &warnings);
        let mut connect = ConnectEnv::new(&env, settings);
        connect.unconnected = servers_unconnected;
        connect.live = servers_live;
        let StartedPieces { results, skipped } = StartedPieces::start(settings, &env).await;
        let registry = Rc::new_cyclic(|self_handle| Registry {
            extensions: Swap::new(Vec::new()),
            tools: Swap::new(Vec::new()),
            commands: RefCell::new(Vec::new()),
            builtin_commands: RefCell::new(Vec::new()),
            reserved: RefCell::new(Vec::new()),
            connect: Some(connect),
            lazy_kernels,
            kernel_start: AsyncMutex::new(()),
            pending_kernels: Mutex::new(HashMap::new()),
            eval,
            self_handle: self_handle.clone(),
            hook_timeout: Duration::from_millis(
                settings.get::<ExtensionsSettings>().hook_timeout_ms,
            ),
            hook_max_output_bytes: settings.get::<HooksSettings>().max_output_bytes,
            hook_poll: Duration::from_millis(settings.get::<HooksSettings>().poll_ms.max(1)),
            bun: settings.get::<ExtensionsSettings>().bun.clone(),
            output_max_bytes: env.app.mcp.output_max_bytes,
            spill_dir: env.spill_dir.to_path_buf(),
            tool_name_max_length: env.app.mcp.max_tool_name_length,
            routes: Routes::default(),
            warnings,
            warned_tabs: RefCell::new(HashSet::new()),
            failed_rows: RefCell::new(Vec::new()),
            stage: RefCell::new(None),
            bun_skipped: skipped,
        });
        let mut exts: Vec<Arc<Extension>> = Vec::new();
        // Only `reload` settles a row diff against the failed rows; here they are dropped.
        let mut failed = BTreeMap::new();
        let start_warnings = if env.kept_servers {
            Warnings::default()
        } else {
            registry.warnings.clone()
        };
        for (name, reason) in unconnected {
            fail_start(
                &start_warnings,
                &registry.failed_rows,
                &mut failed,
                &RowKey::new(name.as_str()),
                reason,
            );
        }
        for connected in configured {
            if connected.frank.is_none() {
                continue;
            }
            match row_extension(
                &connected.name,
                connected.client.clone(),
                &connected.config,
                &env.app.mcp,
            ) {
                Ok(ext) => {
                    let ext = Arc::new(ext);
                    wire(&registry.routes, &registry.warnings, &ext);
                    exts.push(ext);
                }
                Err(reason) => fail_start(
                    &start_warnings,
                    &registry.failed_rows,
                    &mut failed,
                    &RowKey::new(connected.name.as_str()),
                    &reason,
                ),
            }
        }
        for result in results {
            match result {
                Ok(opened) => {
                    *registry.stage.borrow_mut() = Some(opened.stage);
                    let ext = Arc::new(opened.ext);
                    wire(&registry.routes, &registry.warnings, &ext);
                    exts.push(ext);
                }
                Err(warning) => warn(&registry.warnings, warning),
            }
        }
        registry.install(exts);
        registry
    }
    /// Replaces the `bash.withholdEnv` list that later kernel starts read.
    pub fn set_withhold_env(&self, names: &[String]) {
        if let Some(connect) = &self.connect {
            *lock(&connect.withhold_env) = names.to_vec();
        }
    }

    /// Replaces the `bash.buildShims` directory that later kernel starts read.
    pub fn set_build_shims(&self, dir: &str) {
        if let Some(connect) = &self.connect {
            *lock(&connect.build_shims) = dir.to_owned();
        }
    }

    /// An empty registry, for a session with no extensions or with `--no-tools`.
    pub fn empty() -> Rc<Registry> {
        Self::with_eval(
            toml::from_str(<EvalSettings as Group>::DEFAULTS)
                .expect("the built-in eval defaults parse"),
            Vec::new(),
        )
    }

    /// The registry a prompt dump builds: the eval settings and lazy kernels a run would have, and
    /// no process. Its warnings are dropped, since a dump prints none.
    pub fn process_free(
        settings: &Settings,
        grants: &[String],
        cwd: &Path,
        trusted: bool,
    ) -> Rc<Registry> {
        let eval = settings.get::<EvalSettings>().clone();
        let lazy_kernels =
            lazy_kernels(settings, &eval, grants, cwd, trusted, &Warnings::default());
        Self::with_eval(eval, lazy_kernels)
    }

    fn with_eval(eval: EvalSettings, lazy_kernels: Vec<Bundled>) -> Rc<Registry> {
        Rc::new(Registry {
            extensions: Swap::new(Vec::new()),
            tools: Swap::new(Vec::new()),
            commands: RefCell::new(Vec::new()),
            builtin_commands: RefCell::new(Vec::new()),
            reserved: RefCell::new(Vec::new()),
            connect: None,
            lazy_kernels,
            kernel_start: AsyncMutex::new(()),
            pending_kernels: Mutex::new(HashMap::new()),
            eval,
            self_handle: RcWeak::new(),
            bun: String::from("bun"),
            hook_timeout: Duration::ZERO,
            hook_max_output_bytes: 0,
            // Never read: an empty registry runs no hooks. The value is the `hooks.pollMs` default.
            hook_poll: Duration::from_millis(10),
            output_max_bytes: 0,
            spill_dir: PathBuf::from("scratch"),
            tool_name_max_length: 0,
            routes: Routes::default(),
            warnings: Warnings::default(),
            warned_tabs: RefCell::new(HashSet::new()),
            failed_rows: RefCell::new(Vec::new()),
            stage: RefCell::new(None),
            bun_skipped: Vec::new(),
        })
    }

    /// The line a call to the granted tool `tool` answers when its bundled piece was skipped because
    /// Bun is not installed, `None` for any other name.
    pub fn bun_skip_line(&self, tool: &str) -> Option<&'static str> {
        self.bun_skipped
            .iter()
            .find(|(name, _)| *name == tool)
            .map(|(_, line)| *line)
    }

    /// Brings the running rows in line with `loaded`: a row that left, or whose config or binary
    /// changed, is stopped; a row that arrived or changed is started; the others keep running. The
    /// bundled pieces never change. A load with errors changes nothing.
    pub async fn reload(&self, loaded: &LoadedMcpConfig) -> RowDiff {
        let Some(env) = self.connect.as_ref().filter(|_| loaded.errors.is_empty()) else {
            return RowDiff::between::<McpServerConfig>(&BTreeMap::new(), &BTreeMap::new());
        };
        self.failed_rows.borrow_mut().clear();
        let mut wanted: BTreeMap<RowKey, &McpServerConfig> = BTreeMap::new();
        let mut order = Vec::new();
        for entry in &loaded.servers {
            let key = RowKey::new(entry.name.as_str());
            if entry.config.enabled && entry.config.frank.is_some() && !wanted.contains_key(&key) {
                wanted.insert(key.clone(), &entry.config);
                order.push(key);
            }
        }
        let old = self.extensions.snapshot();
        let owned: Vec<ChildKey> = old
            .iter()
            .filter(|ext| matches!(ext.origin, Origin::Row(_)))
            .map(|ext| ChildKey::Ext(ext.name.clone()))
            .collect();
        let mut binaries = env.supervisor.binaries(owned).await;
        let running: BTreeMap<RowKey, RunningRow<'_, McpServerConfig>> = old
            .iter()
            .filter_map(|ext| {
                let Origin::Row(config) = &ext.origin else {
                    return None;
                };
                let binary = binaries
                    .remove(&ChildKey::Ext(ext.name.clone()))
                    .unwrap_or(Binary {
                        started: None,
                        on_disk: None,
                    });
                Some((
                    RowKey::new(ext.name.clone()),
                    RunningRow {
                        config: config.as_ref(),
                        binary,
                    },
                ))
            })
            .collect();
        let diff = RowDiff::between(&running, &wanted);
        if diff.is_empty() {
            lock(&env.unconnected).clear();
            return diff;
        }
        let stop_keys: Vec<ChildKey> = diff.stops().map(RowKey::child).collect();
        // The rows this reload changes leave the server set here and are closed once, below. A row
        // the registry refused at open is on the set without an extension.
        let replaced: Vec<Connected> = {
            let mut live = lock(&env.live);
            let (replaced, kept): (Vec<_>, Vec<_>) =
                std::mem::take(&mut *live).into_iter().partition(|server| {
                    server.frank.is_some() && diff.iter().any(|(key, _)| key.name() == server.name)
                });
            *live = kept;
            replaced
        };
        for key in diff.stops() {
            if let Some(ext) = row_of(&old, key.name()) {
                unwire(ext);
            }
        }
        for server in &replaced {
            server.client.close().await;
        }
        let mut failed = BTreeMap::new();
        let mut specs = Vec::new();
        let mut direct = Vec::new();
        for key in diff.starts() {
            match stdio_spec(key, wanted[key], env).await {
                Ok(Some(spec)) => specs.push(spec),
                Ok(None) => direct.push(key),
                Err(reason) => {
                    fail_start(&self.warnings, &self.failed_rows, &mut failed, key, &reason)
                }
            }
        }
        let started = env.supervisor.reload_rows(stop_keys, specs).await;
        let mut results: Vec<(RowKey, Result<McpClient, String>)> = Vec::new();
        for key in direct {
            let cancel = CancellationToken::new();
            let result = within_startup_cap(
                env.mcp.startup_wait_secs,
                &cancel,
                McpClient::connect_keyed(
                    key.child(),
                    key.name(),
                    wanted[key],
                    &env.mcp,
                    &env.children,
                    &env.supervisor,
                    &env.cwd,
                    &env.root_session_id,
                    None,
                    &env.caps,
                    Vec::new(),
                    &cancel,
                ),
            )
            .await;
            results.push((key.clone(), result));
        }
        for row in started {
            let ChildKey::Ext(name) = row.spec.key.clone() else {
                unreachable!("reload_rows starts only extension rows");
            };
            let key = RowKey::new(name.clone());
            let cfg = wanted[&key];
            let result = match row.conn {
                Ok(conn) => {
                    let cancel = CancellationToken::new();
                    within_startup_cap(
                        env.mcp.startup_wait_secs,
                        &cancel,
                        client::connect_adopted(
                            row.spec,
                            conn,
                            &env.mcp,
                            &env.children,
                            &env.supervisor,
                            &cancel,
                            client::effective_timeout(cfg, &env.mcp),
                            &name,
                            cfg,
                            &env.caps,
                        ),
                    )
                    .await
                }
                Err(error) => Err(error.message),
            };
            results.push((key, result));
        }
        let mut fresh: BTreeMap<RowKey, Arc<Extension>> = BTreeMap::new();
        for (key, result) in results {
            let cfg = wanted[&key];
            let client = match result {
                Ok(client) => Arc::new(client),
                Err(reason) => {
                    fail_start(
                        &self.warnings,
                        &self.failed_rows,
                        &mut failed,
                        &key,
                        &reason,
                    );
                    continue;
                }
            };
            match row_extension(key.name(), client.clone(), cfg, &env.mcp) {
                Ok(ext) => {
                    let ext = Arc::new(ext);
                    wire(&self.routes, &self.warnings, &ext);
                    fresh.insert(key, ext);
                }
                Err(reason) => {
                    client.stop().await;
                    fail_start(
                        &self.warnings,
                        &self.failed_rows,
                        &mut failed,
                        &key,
                        &reason,
                    );
                }
            }
        }
        let diff = diff.settle(&failed.keys().cloned().collect());
        *lock(&env.unconnected) = failed
            .into_iter()
            .map(|(key, reason)| (key.name().to_owned(), reason))
            .collect();
        {
            let mut live = lock(&env.live);
            live.extend(fresh.iter().map(|(key, ext)| Connected {
                name: key.name().to_owned(),
                client: ext.client.clone(),
                config: wanted[key].clone(),
                frank: wanted[key].frank.clone(),
            }));
            // Frank rows in config order, as `open` lists them: the order settles a name clash.
            live.sort_by_key(|server| order.iter().position(|key| key.name() == server.name));
        }
        let mut next = Vec::new();
        for key in &order {
            if let Some(ext) = fresh.remove(key) {
                next.push(ext);
            } else if !diff.iter().any(|(changed, _)| changed == key)
                && let Some(ext) = row_of(&old, key.name())
            {
                next.push(ext.clone());
            }
        }
        next.extend(
            old.iter()
                .filter(|ext| matches!(ext.origin, Origin::Piece))
                .cloned(),
        );
        self.install(next);
        for (key, change) in diff.iter() {
            warn(
                &self.warnings,
                format!("extension {}: {}", key.name(), change.verb()),
            );
        }
        diff
    }

    /// Replaces the extensions, their tools and their commands together. It is the only writer of
    /// the three lists.
    fn install(&self, extensions: Vec<Arc<Extension>>) {
        let (tools, mut commands) = derive(
            &extensions,
            &self.reserved.borrow(),
            self.tool_name_max_length,
            &self.warnings,
        );
        let builtin_guard = self.builtin_commands.borrow();
        let builtin: Vec<&str> = builtin_guard.iter().map(String::as_str).collect();
        settle_commands(&mut commands, &builtin, &self.warnings);
        self.extensions.store(extensions);
        self.tools.store(tools);
        *self.commands.borrow_mut() = commands;
        // The panel reads the tally, so every generation declares its hooks here, where the
        // extension list is replaced.
        crate::hooks::Tally::shared().declare(self.declared_hooks());
    }

    /// Drops this registry's hold on the staged sources. A restart execs the process and skips Drop,
    /// so `Chat::close` calls this instead of relying on the last holder dropping.
    pub fn release_stage(&self) {
        self.stage.take();
    }

    /// The runner that executes TypeScript and JavaScript hook files. The runner staged with this
    /// registry's sources wins when it is present; otherwise the runner is found beside the binary
    /// or in the checkout.
    pub fn hook_runner(&self) -> Option<HookRunner> {
        // A session that started no bundled piece holds no stage, but a TypeScript or JavaScript
        // hook still wants the staged runner. Stage it on demand; on failure the search below
        // still applies.
        if self.stage.borrow().is_none()
            && let Ok(staged) = stage()
        {
            *self.stage.borrow_mut() = Some(staged);
        }
        let staged = self
            .stage
            .borrow()
            .as_ref()
            .map(|stage| stage.root.join("ext-ts").join("frank-ts-hook-runner.ts"));
        match staged.filter(|path| path.is_file()) {
            Some(runner) => Some(HookRunner {
                bun: self.bun.clone(),
                runner,
            }),
            None => find_hook_runner(&self.bun),
        }
    }

    /// Routes the requests and restarts of `root` to the returned receiver. A later call for the
    /// same root replaces the channel.
    pub fn attach(&self, root: &str) -> mpsc::UnboundedReceiver<Pump> {
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.routes).insert(root.to_owned(), tx);
        rx
    }

    /// Stops routing to `root`.
    pub fn detach(&self, root: &str) {
        lock(&self.routes).remove(root);
    }

    /// The hooks of every extension that declares a hook, for `root`.
    pub fn hooks(&self, root: &str) -> Hooks {
        collect_hooks(self, root, self.extensions.iter())
    }

    /// The hooks of one extension for `root`, or `None` when no extension has that name.
    pub fn hooks_for(&self, root: &str, ext: &str) -> Option<Hooks> {
        let ext = self.extension(ext)?;
        Some(collect_hooks(self, root, std::iter::once(ext)))
    }

    /// The extensions that answer a `PermissionRequest` for `root`, `None` when no row declares it.
    /// The gate holds a call that this answers before it asks the human.
    pub fn permission_hook(&self, root: &str) -> Option<Arc<dyn PermissionRequestHook>> {
        let declaring: Vec<RemoteHooks> = self
            .extensions
            .iter()
            .filter(|ext| ext.caps.hooks.contains(&HookEvent::PermissionRequest))
            .map(|ext| remote_hooks(self, root, &ext))
            .collect();
        (!declaring.is_empty())
            .then(|| Arc::new(PermissionHooks(declaring)) as Arc<dyn PermissionRequestHook>)
    }

    /// Every hook an extension declares, one row per extension and event. The list is what the
    /// panel shows whether or not a hook fired.
    pub fn declared_hooks(&self) -> Vec<crate::hooks::Declared> {
        let mut declared = Vec::new();
        for ext in self.extensions.iter() {
            let guards = ext
                .caps
                .hooks
                .iter()
                .map(|event| event.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            for event in &ext.caps.hooks {
                declared.push(crate::hooks::Declared {
                    key: crate::hooks::Key::new(&ext.name, *event),
                    file: ext.file.clone(),
                    http: ext.http,
                    guards: guards.clone(),
                });
            }
        }
        declared
    }

    /// The Frank names of the tools the extension `ext` provides.
    pub fn tools_of(&self, ext: &str) -> BTreeSet<String> {
        self.tools
            .iter()
            .filter(|tool| tool.ext.as_ref() == ext)
            .map(|tool| tool.name.to_string())
            .collect()
    }

    /// The tools granted by name, in registry order, for `root`. The second value holds the granted
    /// names that no extension provides, in grant order.
    pub fn agent_tools(
        &self,
        grants: &[String],
        root: &str,
    ) -> (Vec<Box<dyn AgentTool>>, Vec<String>) {
        let root: Arc<str> = Arc::from(root);
        let granted = |name: &str| {
            grants
                .iter()
                .any(|grant| grant == WILDCARD || grant == name)
        };
        let mut tools: Vec<Box<dyn AgentTool>> = self
            .tools
            .iter()
            .filter(|tool| granted(tool.name.as_ref()))
            .filter_map(|tool| {
                let ext = self.extension(&tool.ext)?;
                if ext.lease.is_some() {
                    // A kernel remote (a lease is present) must park retrievably:
                    // key its pending slot by kernel identity, as `eval_tool` does,
                    // so a directly granted kernel cell's detached result is found
                    // by the next call on the same kernel.
                    let kernel = format!("{}\0{}", ext.name, tool.remote);
                    Some(ext_tool_with_pending(
                        &ext,
                        &tool.remote,
                        tool.definition.clone(),
                        root.clone(),
                        self.output_max_bytes,
                        &self.spill_dir,
                        self.pending_slot(&kernel),
                    ))
                } else {
                    Some(ext_tool(
                        &ext,
                        &tool.remote,
                        tool.definition.clone(),
                        root.clone(),
                        self.output_max_bytes,
                        &self.spill_dir,
                    ))
                }
            })
            .collect();
        if grants.iter().any(|grant| grant == frank_tool_api::names::EVAL.as_str()) {
            tools.extend(self.eval_tool(root.clone()));
        }
        let missing = grants
            .iter()
            .filter(|grant| {
                let grant = grant.as_str();
                grant != WILDCARD
                    && grant != frank_tool_api::names::EVAL.as_str()
                    && !self.tools.iter().any(|tool| tool.name.as_ref() == grant)
            })
            .cloned()
            .collect();
        (tools, missing)
    }

    /// Runs the extension command `name` for `session_id`.
    pub async fn run_command(
        &self,
        session_id: &str,
        name: &str,
        args: &str,
        cancel: &CancellationToken,
    ) -> anyhow::Result<CommandReply> {
        let Some(ext_name) = self
            .commands
            .borrow()
            .iter()
            .find(|(_, spec)| spec.name == name)
            .map(|(ext, _)| ext.clone())
        else {
            anyhow::bail!("unknown command /{name}");
        };
        let ext = self.extension(&ext_name).ok_or_else(|| {
            anyhow::anyhow!("/{name} failed: extension {ext_name} is not connected")
        })?;
        let request = CommandRequest {
            session_id: session_id.to_owned(),
            name: name.to_owned(),
            args: args.to_owned(),
        };
        let params = serde_json::to_value(request)?;
        let policy = CallPolicy {
            timeout: ext.command_timeout,
            wait_after_cancel: None,
        };
        let answer = ext
            .client
            .request_with(COMMAND, params, policy, cancel)
            .await
            .map_err(|failure| match Miss::from(failure) {
                Miss::Timeout(ms) => anyhow::anyhow!("/{name} timed out after {ms}ms"),
                Miss::Failure(message) => anyhow::anyhow!("/{name} failed: {message}"),
            })?;
        serde_json::from_value(answer).map_err(|error| anyhow::anyhow!("/{name} failed: {error}"))
    }

    /// Drops the extension commands named like a built-in command, and the later of two commands
    /// with one name. The built-in names are kept, so a reload settles against them too.
    pub fn resolve_commands(&self, builtin: &[&str]) {
        *self.builtin_commands.borrow_mut() =
            builtin.iter().map(|name| (*name).to_owned()).collect();
        settle_commands(&mut self.commands.borrow_mut(), builtin, &self.warnings);
    }

    /// The settled extension commands, in registry order: what the chat lists under `/` and runs on
    /// Enter.
    pub fn command_specs(&self) -> Vec<CommandSpec> {
        self.commands
            .borrow()
            .iter()
            .map(|(_, spec)| spec.clone())
            .collect()
    }

    /// One row per connected extension, in load order, for the panel's Extensions tab.
    pub fn extension_rows(&self) -> Vec<LoadedExtensionView> {
        let mut rows = Vec::new();
        for ext in &self.extensions {
            let tools = self
                .tools
                .iter()
                .filter(|tool| tool.ext.as_ref() == ext.name.as_ref())
                .count();
            rows.push(LoadedExtensionView {
                harness: harness(&ext.origin, &ext.name),
                name: ext.name.to_string(),
                provides: provides(tools, ext.caps.hooks.len(), ext.caps.commands.len()),
                state: "running".to_owned(),
            });
        }
        rows.extend(self.failed_rows.borrow().iter().cloned());
        rows
    }

    /// The resource roots the connected extensions advertised in their handshake, in load order,
    /// skipping an extension that advertised none. The generation loads its skills, prompt
    /// templates and seats from these directories.
    pub fn resource_roots(&self) -> Vec<ResourceRoots> {
        self.extensions
            .iter()
            .map(|ext| ext.caps.roots.clone())
            .filter(|roots| {
                !roots.skills.is_empty()
                    || !roots.prompts.is_empty()
                    || !roots.agents.is_empty()
                    || !roots.seats.is_empty()
                    || !roots.themes.is_empty()
            })
            .collect()
    }

    /// The panel tabs the connected extensions published, in load order, each carrying its
    /// registry id `ext.<extension>.<declared id>`. A tab whose declared id, or whose composed
    /// registry id, is outside the allowed shape is dropped with a warning, drained by
    /// `take_warnings`.
    pub fn extension_tabs(&self) -> Vec<ExtTab> {
        let mut tabs = Vec::new();
        for ext in &self.extensions {
            for tab in &ext.caps.tabs {
                if let Some(tab) = published_tab(&ext.name, tab, &self.warned_tabs, &self.warnings)
                {
                    tabs.push(tab);
                }
            }
        }
        tabs
    }

    /// Drops the extension tools whose names a built-in or plain MCP tool already holds. The names
    /// stay reserved, so a reload drops those tools too.
    pub fn resolve_tools(&self, taken: &[&str]) {
        self.reserved
            .borrow_mut()
            .extend(taken.iter().map(|name| (*name).to_owned()));
        let warnings = &self.warnings;
        let kept: Vec<Arc<ExtTool>> = self
            .tools
            .iter()
            .filter(|tool| {
                if taken.contains(&tool.name.as_ref()) {
                    warn(
                        warnings,
                        format!(
                            "tool {} from extension {} is dropped: the name is already taken",
                            tool.name, tool.ext
                        ),
                    );
                    false
                } else {
                    true
                }
            })
            .collect();
        self.tools.store(kept);
    }

    /// The warnings recorded since the last call, in the order they were recorded. Each extension
    /// that missed events since the last call adds one line with its running count.
    pub fn take_warnings(&self) -> Vec<String> {
        for ext in &self.extensions {
            let missed = ext.dropped_events.load(Ordering::Relaxed);
            if ext.reported_events.swap(missed, Ordering::Relaxed) != missed {
                warn(
                    &self.warnings,
                    format!(
                        "Extension {} missed {missed} events: its queue is full or closed",
                        ext.name
                    ),
                );
            }
        }
        std::mem::take(&mut *lock(&self.warnings))
    }

    /// Posts `event` to each extension that declared its tag. A row whose queue is full or closed
    /// misses the event. The miss is counted, and `take_warnings` reports the count.
    pub fn emit_event(&self, root: &str, event: &AgentEvent) {
        self.post_event(
            EventName::of(event),
            || json!({ "sessionId": root, "event": event }),
        );
    }

    /// Posts a session observe event (`tag` names its kind) to each extension that declared the
    /// tag. `build` runs only when one does, so a session with no subscriber builds nothing.
    pub fn emit_session_event(
        &self,
        root: &str,
        tag: EventName,
        build: impl FnOnce() -> SessionEvent,
    ) {
        self.post_event(tag, || json!({ "sessionId": root, "event": build() }));
    }

    /// The one posting loop both emit functions share. `params` runs once, and only when some
    /// extension declared `tag`. A row whose queue is full or closed misses the event and the miss
    /// is counted.
    fn post_event(&self, tag: EventName, params: impl FnOnce() -> Value) {
        let mut targets = self
            .extensions
            .iter()
            .filter(|ext| ext.caps.events.contains(&tag))
            .peekable();
        if targets.peek().is_none() {
            return;
        }
        let params = params();
        for ext in targets {
            if !ext.client.try_notify(EVENT, Some(params.clone())) {
                ext.dropped_events.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn extension(&self, name: &str) -> Option<Arc<Extension>> {
        self.extensions.iter().find(|ext| ext.name.as_ref() == name)
    }

    /// The `eval` tool over the session's kernels: each language is either a connected kernel or a
    /// lazy one that the first call starts, or `None` when neither exists for any language.
    fn eval_tool(&self, root: Arc<str>) -> Option<Box<dyn AgentTool>> {
        let mut kernels: Vec<(&'static str, KernelEntry)> = Vec::new();
        for (wire, language, piece) in [
            ("python", "py", Bundled::PyEval),
            ("js", "js", Bundled::JsEval),
        ] {
            match self.connected_kernel(wire) {
                Some(ext) => {
                    let Some(def) = ext
                        .client
                        .tools()
                        .into_iter()
                        .find(|tool| tool.name == wire)
                    else {
                        continue;
                    };
                    let definition = ext_definition(&ext.name, wire, &def);
                    let kernel = format!("{}\0{wire}", ext.name);
                    let tool = ext_tool_with_pending(
                        &ext,
                        wire,
                        definition,
                        root.clone(),
                        self.output_max_bytes,
                        &self.spill_dir,
                        self.pending_slot(&kernel),
                    );
                    kernels.push((language, KernelEntry::Ready(tool)));
                }
                None => {
                    if self.lazy_kernels.contains(&piece) {
                        kernels.push((language, KernelEntry::Lazy(piece)));
                    }
                }
            }
        }
        if kernels.is_empty() {
            return None;
        }
        let languages: Vec<&str> = kernels.iter().map(|(language, _)| *language).collect();
        Some(Box::new(EvalTool {
            definition: eval_definition(&languages),
            kernels,
            root,
            registry: self.self_handle.clone(),
        }))
    }

    /// The connected kernel whose wire name is `wire`, an extension that carries a kernel lease. A
    /// user row named `python` or `js` without a lease never hides a kernel.
    fn connected_kernel(&self, wire: &str) -> Option<Arc<Extension>> {
        self.extensions
            .iter()
            .find(|ext| ext.name.as_ref() == wire && ext.lease.is_some())
    }

    /// The pending-result slot for one kernel (`<extension>\0<remote>`), created on first use.
    fn pending_slot(&self, kernel: &str) -> PendingSlot {
        lock(&self.pending_kernels)
            .entry(kernel.to_owned())
            .or_default()
            .clone()
    }

    /// Runs one cell on the kernel of `piece`, starting that kernel on the first call. The start
    /// lock keeps two first calls from spawning two children; the kernel's lease keeps cells one
    /// at a time.
    async fn run_kernel_cell(
        self: &Rc<Self>,
        piece: Bundled,
        root: &str,
        call_id: &str,
        args: &JsonObject,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
    ) -> anyhow::Result<AgentToolResult> {
        let wire = piece.name();
        let Some(connect) = self.connect.as_ref() else {
            return Ok(AgentToolResult::error(format!(
                "eval has no {wire} kernel: extensions are off"
            )));
        };
        if self.connected_kernel(wire).is_none()
            && let Err(KernelGap::NotInstalled(message)) =
                kernel_command(piece, &self.eval, &connect.cwd, connect.trusted)
        {
            return Ok(AgentToolResult::error(message));
        }
        let ext = {
            let _start = self.kernel_start.lock().await;
            match self.connected_kernel(wire) {
                Some(ext) => ext,
                None => match self.start_kernel(piece, connect).await {
                    Ok(ext) => ext,
                    Err(warning) => {
                        return Ok(AgentToolResult::error(format!(
                            "eval failed to start the {wire} kernel: {warning}"
                        )));
                    }
                },
            }
        };
        let Some(def) = ext
            .client
            .tools()
            .into_iter()
            .find(|tool| tool.name == wire)
        else {
            return Ok(AgentToolResult::error(format!(
                "the {wire} kernel offers no {wire} tool"
            )));
        };
        let definition = ext_definition(&ext.name, wire, &def);
        let kernel = format!("{}\0{wire}", ext.name);
        let tool = ext_tool_with_pending(
            &ext,
            wire,
            definition,
            Arc::from(root),
            self.output_max_bytes,
            &self.spill_dir,
            self.pending_slot(&kernel),
        );
        tool.execute_with(call_id, args, signals, on_update).await
    }

    /// Starts one bundled kernel and installs it, so later lookups find it connected and `reload`
    /// keeps it. The caller holds `kernel_start`.
    async fn start_kernel(
        &self,
        piece: Bundled,
        connect: &ConnectEnv,
    ) -> Result<Arc<Extension>, String> {
        let prepared = prepare_kernel(piece, &self.eval, connect)?;
        let opened = connect_prepared(prepared, connect).await?;
        let ext = Arc::new(opened.ext);
        *self.stage.borrow_mut() = Some(opened.stage);
        wire(&self.routes, &self.warnings, &ext);
        let mut exts: Vec<Arc<Extension>> = self.extensions.iter().collect();
        exts.push(Arc::clone(&ext));
        self.install(exts);
        Ok(ext)
    }
}

/// How many warnings a registry keeps. The oldest go first.
const WARNING_LIMIT: usize = 200;

fn warn(warnings: &Warnings, message: String) {
    let mut warnings = lock(warnings);
    if warnings.len() == WARNING_LIMIT {
        warnings.remove(0);
    }
    warnings.push(message);
}

/// The registry tab an extension published, or `None` when the tab is dropped. A declared id
/// outside the allowed shape is dropped, and so is a composed registry id that fails the same
/// check. Each dropped tab warns once per registry, so a publish that asks again adds no line.
fn published_tab(
    name: &str,
    tab: &ExtTab,
    warned: &RefCell<HashSet<(String, String)>>,
    warnings: &Warnings,
) -> Option<ExtTab> {
    let id = format!("ext.{name}.{}", tab.id);
    let message = if !tab_id_ok(&tab.id) {
        format!(
            "tab {} from extension {name} is dropped: its id must be 1 to {TAB_ID_MAX} ASCII lowercase letters, digits, _, - or .",
            tab.id
        )
    } else if !tab_id_ok(&id) {
        if id.len() > TAB_ID_MAX {
            format!(
                "tab {} from extension {name} is dropped: its registry id {id} is {} bytes, but it must be 1 to {TAB_ID_MAX} bytes, so the row name {name} and the tab id {} are too long together",
                tab.id,
                id.len(),
                tab.id
            )
        } else {
            format!(
                "tab {} from extension {name} is dropped: its registry id {id} has a character outside ASCII lowercase letters, digits, _, - or ., so the row name {name} and the tab id {} must use only those",
                tab.id, tab.id
            )
        }
    } else {
        return Some(ExtTab {
            id,
            title: tab.title.clone(),
            body: tab.body.clone(),
        });
    };
    if warned
        .borrow_mut()
        .insert((name.to_owned(), tab.id.clone()))
    {
        warn(warnings, message);
    }
    None
}

/// The harness an extension row names: a bundled piece reports its own name, an `mcp.json` row
/// reports `mcp`.
fn harness(origin: &Origin, name: &str) -> String {
    match origin {
        Origin::Row(_) => "mcp".to_owned(),
        Origin::Piece => name.to_owned(),
    }
}

/// What an extension declared, counted: `2 tools, 1 hook`, with a zero count left out entirely.
fn provides(tools: usize, hooks: usize, commands: usize) -> String {
    let counted = [
        (tools, "tool", "tools"),
        (hooks, "hook", "hooks"),
        (commands, "command", "commands"),
    ];
    let mut parts = Vec::new();
    for (count, one, many) in counted {
        match count {
            0 => {}
            1 => parts.push(format!("1 {one}")),
            count => parts.push(format!("{count} {many}")),
        }
    }
    if parts.is_empty() {
        "nothing declared".to_owned()
    } else {
        parts.join(", ")
    }
}

/// Attaches an extension's requests and restarts to the routes of its tree. Runs once per process,
/// when the process is connected or adopted.
fn wire(routes: &Routes, warnings: &Warnings, ext: &Extension) {
    if matches!(ext.row.scope, ExtScope::Host) {
        warn(
            warnings,
            format!(
                "extension {} frank.scope \"host\" runs one instance per session until U-generation",
                ext.name
            ),
        );
    }
    let (tx, rx) = mpsc::unbounded_channel();
    ext.client.set_request_sink(Some(tx));
    tokio::spawn(route(Arc::downgrade(&ext.client), rx, routes.clone()));
    let routes = routes.clone();
    let name = ext.name.clone();
    let notice: RestartNotice = Arc::new(move || {
        for sink in lock(&routes).values() {
            let _ = sink.send(Pump::Restarted(name.clone()));
        }
    });
    ext.client.set_restart_notice(Some(notice));
}

fn unwire(ext: &Extension) {
    ext.client.set_request_sink(None);
    ext.client.set_restart_notice(None);
}

/// The tools and commands `derive` returns.
type Derived = (Vec<Arc<ExtTool>>, Vec<(Arc<str>, CommandSpec)>);

/// The tools and commands the extensions offer, in extension order. `reserved` holds the names a
/// built-in or plain MCP tool already took. `eval` is always taken.
fn derive(
    extensions: &[Arc<Extension>],
    reserved: &[String],
    max_len: usize,
    warnings: &Warnings,
) -> Derived {
    let mut used = HashSet::from([frank_tool_api::names::EVAL.as_str().to_owned()]);
    let mut tools = Vec::new();
    let mut commands = Vec::new();
    for ext in extensions {
        let listed = ext.client.tools();
        let mut pairs = Vec::new();
        for (remote, name) in &ext.row.tools {
            if remote == WILDCARD && name == WILDCARD {
                // Every listed tool that no explicit row maps, under its own name.
                for tool in listed
                    .iter()
                    .filter(|tool| !ext.row.tools.contains_key(&tool.name))
                {
                    if frank_mcp::mcp::config::is_tool_name(&tool.name, max_len) {
                        pairs.push((tool.name.clone(), tool.name.clone()));
                    } else {
                        warn(
                            warnings,
                            format!(
                                "Extension {} failed: tool name {:?} must be 1 to {} ASCII letters, digits, _ or -; it is dropped",
                                ext.name, tool.name, max_len
                            ),
                        );
                    }
                }
            } else {
                pairs.push((remote.clone(), name.clone()));
            }
        }
        for (remote, name) in &pairs {
            let Some(def) = listed.iter().find(|tool| &tool.name == remote) else {
                warn(
                    warnings,
                    format!(
                        "Extension {} failed: tool {remote} is not in its tools/list",
                        ext.name
                    ),
                );
                continue;
            };
            if reserved.contains(name) || !used.insert(name.clone()) {
                warn(
                    warnings,
                    format!(
                        "tool {name} from extension {} is dropped: the name is already taken",
                        ext.name
                    ),
                );
                continue;
            }
            tools.push(Arc::new(ExtTool {
                name: Arc::from(name.as_str()),
                ext: ext.name.clone(),
                remote: remote.clone(),
                definition: ext_definition(&ext.name, name, def),
            }));
        }
        for spec in &ext.caps.commands {
            commands.push((ext.name.clone(), spec.clone()));
        }
    }
    (tools, commands)
}

/// Where a row's hooks run: its launch command, or its URL for an HTTP row.
fn location(cfg: &McpServerConfig) -> (String, bool) {
    match &cfg.transport {
        McpTransport::Stdio { command, args, .. } => (
            std::iter::once(command.clone())
                .chain(args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" "),
            false,
        ),
        McpTransport::Http { url, .. } => (url.clone(), true),
    }
}

/// Builds the extension of a frank row from its connected client. A client that answered no frank
/// capability is refused.
fn row_extension(
    name: &str,
    client: Arc<McpClient>,
    cfg: &McpServerConfig,
    mcp: &McpConfig,
) -> Result<Extension, String> {
    let Some(caps) = client.frank_caps() else {
        return Err("no frank capability".to_owned());
    };
    let Some(row) = cfg.frank.clone() else {
        return Err("not a frank row".to_owned());
    };
    let timeout = client::effective_timeout(cfg, mcp);
    let (file, http) = location(cfg);
    Ok(Extension {
        name: Arc::from(name),
        caps,
        client,
        row,
        file,
        http,
        lease: None,
        call: CallPolicy {
            timeout,
            wait_after_cancel: None,
        },
        command_timeout: timeout,
        dropped_events: AtomicU64::new(0),
        reported_events: AtomicU64::new(0),
        origin: Origin::Row(Box::new(cfg.clone())),
    })
}

/// The spawn spec of a stdio row, built the way `McpClient::connect_keyed` builds it. `None` for an
/// HTTP row, which has no child process to supervise.
async fn stdio_spec(
    key: &RowKey,
    cfg: &McpServerConfig,
    env: &ConnectEnv,
) -> Result<Option<ChildSpec>, String> {
    let McpTransport::Stdio {
        command,
        args,
        env: vars,
        cwd,
    } = &cfg.transport
    else {
        return Ok(None);
    };
    let vars = resolve_env(key.name(), vars, &env.mcp, &env.caps).await?;
    let expanded = |value: &str| {
        expand_tilde(value)
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|error| format!("{}: {error}", key.name()))
    };
    let cwd = match cwd {
        Some(dir) => PathBuf::from(expanded(dir)?),
        None => env.cwd.clone(),
    };
    Ok(Some(ChildSpec {
        key: key.child(),
        scope: Scope::Session(env.root_session_id.clone()),
        argv: std::iter::once(command)
            .chain(args)
            .map(String::as_str)
            .map(expanded)
            .collect::<Result<Vec<_>, _>>()?,
        env: vars,
        env_remove: Vec::new(),
        cwd,
        restart: env.children.restart(),
        stop: env.children.stop(),
        stderr_tail_chars: env.children.stderr_tail_chars,
    }))
}

fn fail_start(
    warnings: &Warnings,
    rows: &RefCell<Vec<LoadedExtensionView>>,
    failed: &mut BTreeMap<RowKey, String>,
    key: &RowKey,
    reason: &str,
) {
    warn(
        warnings,
        format!("Extension {} failed: {reason}", key.name()),
    );
    rows.borrow_mut().push(LoadedExtensionView {
        harness: "mcp".to_owned(),
        name: key.name().to_owned(),
        provides: "did not start".to_owned(),
        state: format!("failed: {reason}"),
    });
    failed.insert(key.clone(), reason.to_owned());
}

fn row_of<'a>(extensions: &'a [Arc<Extension>], name: &str) -> Option<&'a Arc<Extension>> {
    extensions
        .iter()
        .find(|ext| matches!(ext.origin, Origin::Row(_)) && ext.name.as_ref() == name)
}

/// Sends each request of one extension to the session it names. A request that names no session,
/// or a session that is not attached, is answered by the host with an error.
async fn route(
    client: Weak<McpClient>,
    mut requests: mpsc::UnboundedReceiver<ServerRequest>,
    routes: Routes,
) {
    while let Some(request) = requests.recv().await {
        // Only `frank/tools/call`, its batch lookup and `frank.config/call` are requests a frank
        // row may make. `notifications/cancelled` is the other message routed here, and it takes
        // no answer.
        if !matches!(
            request.method.as_str(),
            TOOLS_CALL | TOOLS_CONCURRENCY | "frank.config/call" | "notifications/cancelled"
        ) {
            let message = format!("Method not found: {}", request.method);
            reject(&client, request, METHOD_NOT_FOUND, &message).await;
            continue;
        }
        let session = request
            .params
            .as_ref()
            .and_then(|params| params.get("sessionId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(session) = session else {
            let message = "sessionId is missing or not a string";
            reject(&client, request, INVALID_PARAMS, message).await;
            continue;
        };
        let target = lock(&routes).get(&session).cloned();
        let Some(target) = target else {
            reject(
                &client,
                request,
                UNKNOWN_SESSION,
                &format!("unknown session {session}"),
            )
            .await;
            continue;
        };
        if let Err(mpsc::error::SendError(Pump::Request(request))) =
            target.send(Pump::Request(request))
        {
            reject(
                &client,
                request,
                UNKNOWN_SESSION,
                &format!("unknown session {session}"),
            )
            .await;
        }
    }
}

async fn reject(client: &Weak<McpClient>, request: ServerRequest, code: i64, message: &str) {
    if let Some(client) = client.upgrade() {
        let error = RpcError {
            code,
            message: message.to_owned(),
        };
        let _ = client.respond(request.id, Err(error)).await;
    }
}

fn settle_commands(
    commands: &mut Vec<(Arc<str>, CommandSpec)>,
    taken: &[&str],
    warnings: &Warnings,
) {
    let mut seen: HashSet<String> = taken.iter().map(|name| (*name).to_owned()).collect();
    commands.retain(|(ext, spec)| {
        if seen.insert(spec.name.clone()) {
            true
        } else {
            warn(
                warnings,
                format!(
                    "command /{} from extension {ext} is dropped: the name is already taken",
                    spec.name
                ),
            );
            false
        }
    });
}

fn collect_hooks(
    registry: &Registry,
    root: &str,
    exts: impl Iterator<Item = Arc<Extension>>,
) -> Hooks {
    let mut call: Vec<Arc<dyn CallHooks>> = Vec::new();
    let mut stop: Vec<Arc<dyn StopHooks>> = Vec::new();
    let mut session: Vec<Arc<dyn SessionHooks>> = Vec::new();
    let mut request: Vec<Arc<dyn RequestHooks>> = Vec::new();
    for ext in exts {
        let remote = remote_hooks(registry, root, &ext);
        let declares = |event: HookEvent| ext.caps.hooks.contains(&event);
        if declares(HookEvent::PreToolUse) || declares(HookEvent::PostToolUse) {
            call.push(Arc::new(remote.clone()));
        }
        if declares(HookEvent::Stop) {
            stop.push(Arc::new(remote.clone()));
        }
        if declares(HookEvent::Context) || declares(HookEvent::ContextWithSystem) {
            request.push(Arc::new(remote.clone()));
        }
        if declares(HookEvent::SessionStart)
            || declares(HookEvent::UserPromptSubmit)
            || declares(HookEvent::SessionEnd)
            || declares(HookEvent::SessionBeforeTree)
            || declares(HookEvent::UserBash)
        {
            session.push(Arc::new(remote));
        }
    }
    Hooks {
        call: call.into(),
        stop: stop.into(),
        session: session.into(),
        request: request.into(),
    }
}

/// Whether a bundled piece serves a tool this session's agent is granted, by the same rule
/// `agent_tools` applies: a grant reaches a name by naming it, or with `*`. A kernel also backs the
/// `eval` tool, which only the grant naming `eval` reaches, so `*` alone does not start one. The
/// browser piece starts only when a grant names `browser_read` and TS extensions are allowed: its
/// piece runs on Bun like the TS host, and a wildcard grant must not start a Bun sidecar in every
/// session. The TypeScript host is not decided by grants: it serves hooks, commands and tabs as
/// well as tools, and a lane with no tool grant still raises hooks at it, so `extensions.ts` and
/// its roots decide it.
fn wanted(piece: Bundled, settings: &Settings, grants: &[String]) -> bool {
    match piece {
        Bundled::TsHost => true,
        Bundled::Browser => {
            settings.get::<ExtensionsSettings>().ts
                && grants
                    .iter()
                    .any(|grant| grant == frank_browser::protocol::READ_TOOL)
        }
        Bundled::PyEval | Bundled::JsEval => {
            grants.iter().any(|grant| grant == frank_tool_api::names::EVAL.as_str()) || own_tools_reached(piece, settings, grants)
        }
    }
}

/// Whether a grant reaches a kernel's own wire tools (`eval.pythonTools` or `eval.jsTools` naming
/// one, or `*` over a non-empty map). Such a session can use the kernel without ever calling
/// `eval`, so its kernel starts at open and its tools are in the list from the first turn.
fn own_tools_reached(piece: Bundled, settings: &Settings, grants: &[String]) -> bool {
    let eval = settings.get::<EvalSettings>();
    let tools = match piece {
        Bundled::PyEval => &eval.python_tools,
        Bundled::JsEval => &eval.js_tools,
        _ => return false,
    };
    tools_reached(tools, grants)
}

/// Whether a grant reaches one of a row's tools, by the rule `agent_tools` applies: a grant reaches a
/// name by naming it, or with `*`. `tools` maps a tool's agent-visible name to its own. Shared by the
/// bundled kernels and the frank rows a seat session starts (`LoadedMcpConfig::keep_reached`).
pub(crate) fn tools_reached(tools: &BTreeMap<String, String>, grants: &[String]) -> bool {
    tools.values().any(|name| {
        grants
            .iter()
            .any(|grant| grant == WILDCARD || grant == name)
    })
}

/// Awaits one start for `secs`. On the cap the start is cancelled, and a client that connected
/// anyway is stopped, so its child does not outlive the failure. The error names the cap.
async fn within_startup_cap(
    secs: u64,
    cancel: &CancellationToken,
    connect: impl Future<Output = Result<McpClient, String>>,
) -> Result<McpClient, String> {
    let mut connect = pin!(connect);
    tokio::select! {
        result = &mut connect => result,
        () = tokio::time::sleep(Duration::from_secs(secs)) => {
            cancel.cancel();
            if let Ok(client) = connect.await {
                client.stop().await;
            }
            Err(format!("did not connect within {secs}s"))
        }
    }
}
