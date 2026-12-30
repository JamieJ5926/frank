//! MCP (Model Context Protocol) config and client. Stdio servers run as children of the
//! supervisor, which restarts them and stops their process groups.

use std::path::Path;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::task::{JoinError, JoinHandle};
use tokio_util::sync::CancellationToken;

use self::client::McpClient;
use self::config::{FrankRow, LoadedMcpConfig, McpServerConfig, McpTransport};
use self::reload::SurfaceResult;
use crate::supervisor::ChildrenConfig;
use crate::supervisor::SupervisorHandle;
use frank_config::app::McpConfig;
use frank_settings::mcp::McpSettings;

/// Locks a state mutex. The guarded maps are never left half-updated by a panic,
/// so a poisoned lock is still safe to use.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A connect task that ended without a value, as the failed row's reason. A task that panicked
/// carries its panic payload, so the server's line names what went wrong; a task cancelled with
/// the run says that instead.
pub fn join_failure(error: JoinError) -> String {
    match error.try_into_panic() {
        Ok(payload) => payload
            .downcast_ref::<&'static str>()
            .map(|message| message.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "connect task panicked".to_owned()),
        Err(_) => "connect task was cancelled".to_owned(),
    }
}

pub mod client;
pub mod config;
mod http;
pub mod mask;
pub mod oauth;
pub mod reload;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerState {
    Connecting,
    Connected,
    Failed(String),
    Disconnected,
    Disabled,
    Closed,
}

impl ServerState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Failed(_) => "failed",
            Self::Disconnected => "disconnected",
            Self::Disabled => "disabled",
            Self::Closed => "closed",
        }
    }
}

/// The frank rows that did not start, as `(name, reason)`. The servers of a run own the list and the
/// extension registry replaces it on reload, so a rebuild that keeps the servers lists them too.
pub type Unconnected = Arc<Mutex<Vec<(String, String)>>>;

/// The connected servers of a run. The servers own the list and close what is on it; the extension
/// registry replaces the frank rows it restarts, starts or stops on reload, so a rebuild that keeps
/// the servers gets the clients that are running.
pub type Live = Arc<Mutex<Vec<Connected>>>;

/// The MCP servers a run owns. `reload` swaps the rows that changed and `close` stops them when the
/// run ends, through the supervisor that runs their stdio children. `Drop` kills any process group
/// left behind on an abnormal exit.
#[derive(Default)]
pub struct McpServers {
    live: Live,
    supervisor: Option<Arc<SupervisorHandle>>,
    failures: Mutex<Vec<String>>,
    unconnected: Unconnected,
    /// The root session that frank rows are scoped to. Reloads connect new rows under it.
    root_session_id: String,
}

impl McpServers {
    /// A set with no servers that still owns a supervisor, so the extension registry opens and
    /// closes with the run.
    pub fn isolated(root_session_id: &str) -> Self {
        Self {
            live: Arc::new(Mutex::new(Vec::new())),
            supervisor: Some(Arc::new(SupervisorHandle::start())),
            failures: Mutex::default(),
            unconnected: Arc::new(Mutex::new(Vec::new())),
            root_session_id: root_session_id.to_owned(),
        }
    }

    /// The supervisor that runs this run's stdio children, if MCP was started.
    pub fn supervisor(&self) -> Option<Arc<SupervisorHandle>> {
        self.supervisor.clone()
    }

    /// Closes every client, then stops every child the supervisor still runs.
    pub async fn close(&self) {
        let live = std::mem::take(&mut *lock(&self.live));
        for server in &live {
            server.client.close().await;
        }
        if let Some(supervisor) = &self.supervisor {
            supervisor.stop_all().await;
        }
    }

    pub fn is_empty(&self) -> bool {
        lock(&self.live).is_empty()
    }

    /// The servers this set holds connected, which a rebuild declares its MCP tools from.
    pub fn connected(&self) -> Vec<Connected> {
        lock(&self.live).clone()
    }

    /// The list `connected` reads, shared with the extension registry.
    pub fn live(&self) -> Live {
        Arc::clone(&self.live)
    }

    /// The list of frank rows that did not start, shared with the extension registry.
    pub fn unconnected(&self) -> Unconnected {
        Arc::clone(&self.unconnected)
    }

    /// Points a kept set of servers at the session that now owns them: a rebuild under a switched
    /// session reloads its own rows, and a row scoped to a session connects under the new one.
    pub fn adopt_root(&mut self, root: &str) {
        self.root_session_id = root.to_owned();
    }

    /// Connect failures from the last `reload`, drained so each one is reported once.
    pub fn take_failures(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.failures))
    }

    /// Brings the live servers in line with `loaded`. A row whose config is unchanged keeps its
    /// connection, a changed MCP row is stopped and reconnected, a removed MCP row is stopped, and a
    /// new MCP row is connected. A row with a `frank` object is never stopped or connected here: the
    /// extension registry applies its change, or it takes effect in a new session. A config error keeps every live
    /// server as it is. The returned servers are every live server, so the rebuilt agent gets the
    /// full set of direct tools.
    pub async fn reload(
        &self,
        loaded: &LoadedMcpConfig,
        app: &McpConfig,
        caps: &McpSettings,
        children: &ChildrenConfig,
        cwd: &Path,
    ) -> (SurfaceResult, Vec<Connected>) {
        if !loaded.errors.is_empty() {
            let servers = lock(&self.live).clone();
            return (
                SurfaceResult::Kept {
                    error: loaded.errors.join("\n"),
                },
                servers,
            );
        }
        let Some(supervisor) = self.supervisor.clone() else {
            return (
                SurfaceResult::Kept {
                    error: "MCP was not started in this run".to_owned(),
                },
                Vec::new(),
            );
        };
        client::dormant::forget();
        let wanted = enabled_rows(loaded);
        let current = std::mem::take(&mut *lock(&self.live));
        let mut kept = Vec::new();
        let mut stopped = Vec::new();
        for server in current {
            let unchanged = wanted
                .iter()
                .any(|(name, config)| *name == server.name && *config == server.config);
            if unchanged || server.config.frank.is_some() {
                kept.push(server);
            } else {
                stopped.push(server);
            }
        }
        for server in &stopped {
            server.client.stop().await;
        }
        let mut new_session: Vec<String> = kept
            .iter()
            .filter(|server| server.config.frank.is_some())
            .filter(|server| {
                !wanted
                    .iter()
                    .any(|(name, config)| *name == server.name && *config == server.config)
            })
            .map(|server| server.name.clone())
            .collect();
        for (name, config) in &wanted {
            let applied = kept
                .iter()
                .any(|server| server.name == *name && server.config == *config);
            if config.frank.is_some() && !applied && !new_session.contains(name) {
                new_session.push(name.clone());
            }
        }
        let is_wanted = |name: &str| {
            wanted
                .iter()
                .any(|(wanted_name, _)| wanted_name.as_str() == name)
        };
        let changed: Vec<String> = stopped
            .iter()
            .filter(|server| is_wanted(server.name.as_str()))
            .filter(|server| !new_session.contains(&server.name))
            .map(|server| server.name.clone())
            .collect();
        let removed: Vec<String> = stopped
            .iter()
            .filter(|server| !is_wanted(server.name.as_str()))
            .map(|server| server.name.clone())
            .collect();
        let connecting: Vec<(String, McpServerConfig)> = wanted
            .into_iter()
            .filter(|(name, config)| {
                config.frank.is_none() && !kept.iter().any(|server| server.name == *name)
            })
            .collect();
        let added: Vec<String> = connecting
            .iter()
            .map(|(name, _)| name.clone())
            .filter(|name| !changed.contains(name))
            .collect();
        let results = connect_entries(
            connecting,
            app,
            caps,
            children,
            &supervisor,
            cwd,
            &loaded.agent_dir,
            &self.root_session_id,
            false,
        )
        .await;
        let mut failures = Vec::new();
        for (name, config, outcome) in results {
            match outcome {
                Ok(client) => kept.push(Connected::new(name, client, config, caps)),
                Err(error) => failures.push(format!("MCP server \"{name}\" failed: {error}")),
            }
        }
        let reconnected = |name: &str| kept.iter().any(|server| server.name == name);
        let new_agent: Vec<String> = changed
            .iter()
            .filter(|name| reconnected(name.as_str()))
            .map(|name| format!("restarted {name}"))
            .collect();
        let live: Vec<String> = added
            .iter()
            .filter(|name| reconnected(name.as_str()))
            .map(|name| format!("added {name}"))
            .chain(removed.iter().map(|name| format!("removed {name}")))
            .chain(
                changed
                    .iter()
                    .filter(|name| !reconnected(name.as_str()))
                    .map(|name| format!("stopped {name} (reconnect failed)")),
            )
            .collect();
        let new_process: Vec<String> = new_session
            .iter()
            .map(|name| format!("{name} takes effect in a new session"))
            .collect();
        let connected = kept.clone();
        *lock(&self.live) = kept;
        *lock(&self.failures) = failures;
        let surface = if new_agent.is_empty() && live.is_empty() && new_process.is_empty() {
            SurfaceResult::Unchanged
        } else {
            SurfaceResult::Applied {
                live,
                next_turn: Vec::new(),
                new_agent,
                new_process,
            }
        };
        (surface, connected)
    }
}

impl Drop for McpServers {
    fn drop(&mut self) {
        if let Some(supervisor) = &self.supervisor {
            supervisor.kill_groups();
        }
    }
}

/// A connected server, with the config it was connected from. `frank` is set for a frank row.
#[derive(Clone)]
pub struct Connected {
    pub name: String,
    pub client: Arc<McpClient>,
    pub config: McpServerConfig,
    pub frank: Option<FrankRow>,
}

impl Connected {
    fn new(name: String, client: McpClient, config: McpServerConfig, caps: &McpSettings) -> Self {
        let frank = config.frank.clone();
        let client = Arc::new(client);
        if frank.is_none() {
            watch_idle(&client, Duration::from_secs(caps.idle_stop_secs));
        }
        Self {
            name,
            client,
            config,
            frank,
        }
    }
}

/// Stops a stdio server's child once no call has ended for `idle`; the next call starts it again.
/// A zero `idle` never stops it. The task holds the client weakly, so it ends with the client.
fn watch_idle(client: &Arc<McpClient>, idle: Duration) {
    if idle.is_zero() || !client.is_stdio() {
        return;
    }
    let weak = Arc::downgrade(client);
    tokio::spawn(async move {
        let mut stopped_at = None;
        loop {
            let Some(client) = weak.upgrade() else {
                return;
            };
            let next = client.idle_check(idle, &mut stopped_at).await;
            drop(client);
            tokio::time::sleep(next).await;
        }
    });
}

/// Connects every enabled server concurrently, each capped by `startup_wait_secs`. Returns the
/// owner of the connected servers, the connected servers, and one message per failed plain row; a
/// failed frank row is on the owner's `unconnected` list instead. All are in config order. Frank
/// rows are scoped to `root_session_id`. A plain stdio row this process has connected before is
/// not started: its child starts on the first call.
pub async fn connect_all(
    loaded: &LoadedMcpConfig,
    app: &McpConfig,
    caps: &McpSettings,
    children: &ChildrenConfig,
    cwd: &Path,
    root_session_id: &str,
) -> (McpServers, Vec<Connected>, Vec<String>) {
    let supervisor = Arc::new(SupervisorHandle::start());
    let results = connect_entries(
        enabled_rows(loaded),
        app,
        caps,
        children,
        &supervisor,
        cwd,
        &loaded.agent_dir,
        root_session_id,
        true,
    )
    .await;

    let mut live = Vec::new();
    let mut failures = Vec::new();
    let mut unconnected = Vec::new();
    for (name, config, outcome) in results {
        match outcome {
            Ok(client) => live.push(Connected::new(name, client, config, caps)),
            Err(error) if config.frank.is_some() => unconnected.push((name, error)),
            Err(error) => failures.push(format!("MCP server \"{name}\" failed: {error}")),
        }
    }
    let connected = live.clone();
    let servers = McpServers {
        live: Arc::new(Mutex::new(live)),
        supervisor: Some(supervisor),
        failures: Mutex::default(),
        unconnected: Arc::new(Mutex::new(unconnected)),
        root_session_id: root_session_id.to_owned(),
    };
    (servers, connected, failures)
}

/// The enabled rows of `loaded` as `(name, config)` pairs, in config order.
fn enabled_rows(loaded: &LoadedMcpConfig) -> Vec<(String, McpServerConfig)> {
    loaded
        .servers
        .iter()
        .filter(|entry| entry.config.enabled)
        .map(|entry| (entry.name.clone(), entry.config.clone()))
        .collect()
}

/// Connects each row concurrently and returns the outcomes in input order. With `dormant`, a plain
/// stdio row connects through the process's tool catalog (`client::dormant`).
#[allow(clippy::too_many_arguments)]
async fn connect_entries(
    entries: Vec<(String, McpServerConfig)>,
    app: &McpConfig,
    caps: &McpSettings,
    children: &ChildrenConfig,
    supervisor: &Arc<SupervisorHandle>,
    cwd: &Path,
    agent_dir: &Path,
    root_session_id: &str,
    dormant: bool,
) -> Vec<(String, McpServerConfig, Result<McpClient, String>)> {
    let mut pending = Vec::with_capacity(entries.len());
    for (name, config) in entries {
        let app = app.clone();
        let caps = caps.clone();
        let children = *children;
        let supervisor = Arc::clone(supervisor);
        let cwd = cwd.to_path_buf();
        let agent_dir = agent_dir.to_path_buf();
        let root = root_session_id.to_owned();
        let task_name = name.clone();
        let task_config = config.clone();
        let task = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            let target = ConnectTarget {
                app: &app,
                caps: &caps,
                children: &children,
                supervisor: &supervisor,
                cwd: &cwd,
                agent_dir: &agent_dir,
                root_session_id: &root,
                cancel: &cancel,
            };
            if dormant
                && task_config.frank.is_none()
                && matches!(task_config.transport, McpTransport::Stdio { .. })
            {
                client::dormant::connect(&task_name, &task_config, &target).await
            } else {
                connect_within(&task_name, &task_config, &target).await
            }
        });
        pending.push((name, config, task));
    }
    join_connects(pending).await
}

/// One server's connect task, kept beside the row it will fill.
type PendingConnect = (
    String,
    McpServerConfig,
    JoinHandle<Result<McpClient, String>>,
);

/// Awaits each connect task in input order, so every outcome stays paired with the row it came
/// from.
async fn join_connects(
    pending: Vec<PendingConnect>,
) -> Vec<(String, McpServerConfig, Result<McpClient, String>)> {
    let mut results = Vec::with_capacity(pending.len());
    for (name, config, task) in pending {
        let outcome = match task.await {
            Ok(outcome) => outcome,
            Err(error) => Err(join_failure(error)),
        };
        results.push((name, config, outcome));
    }
    results
}

/// Where one connect reaches its server: the settings it reads, the supervisor that runs a stdio
/// child, and the directories a row resolves against.
pub struct ConnectTarget<'a> {
    pub app: &'a McpConfig,
    pub caps: &'a McpSettings,
    pub children: &'a ChildrenConfig,
    pub supervisor: &'a Arc<SupervisorHandle>,
    pub cwd: &'a Path,
    pub agent_dir: &'a Path,
    pub root_session_id: &'a str,
    /// Stops the connect when the caller's run is interrupted.
    pub cancel: &'a CancellationToken,
}

/// Connects one server and gives up after `startup_wait_secs`. On the cap the connect is
/// cancelled, and a client that connected anyway is stopped, so its child does not outlive the
/// failure. The error names the cap.
pub async fn connect_within(
    name: &str,
    config: &McpServerConfig,
    target: &ConnectTarget<'_>,
) -> Result<McpClient, String> {
    let app = target.app;
    let cancel = target.cancel.child_token();
    let mut connect = pin!(McpClient::connect(
        name,
        config,
        app,
        target.children,
        target.supervisor,
        target.cwd,
        target.root_session_id,
        target.agent_dir,
        target.caps,
        &cancel
    ));
    tokio::select! {
        result = &mut connect => result,
        () = tokio::time::sleep(Duration::from_secs(app.startup_wait_secs)) => {
            cancel.cancel();
            if let Ok(client) = connect.await {
                client.stop().await;
            }
            Err(format!("did not connect within {}s", app.startup_wait_secs))
        }
    }
}
