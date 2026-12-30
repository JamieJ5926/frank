//! The run environment the base tools read. `Config` holds the values a tool takes already resolved
//! from settings (the bash config, the tool tuning and the host plan). `Services` holds the state
//! the tools share and the seams a pack fills. A seam is `None` in the base agent; the tool it
//! serves is then left out or answers its absent-service text.

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use frank_machine::host::{HostPlan, PathPolicy};
use frank_sandbox::Sandbox;
use frank_machine::host::bash_config::BashConfig;
use frank_session::session::store::SessionManager;
use frank_session::session::todo::TodoList;
use frank_settings::tool_tuning::ToolTuning;
use frank_tool_api::api::{ToolEntry, ToolEnv, ToolHost};
use frank_tool_api::dispatch::Catalog;
use frank_tool_api::lane_watcher::LaneWatcher;
use frank_tool_api::doc_lookup::DocLookup;
use frank_tool_api::path_refusal::{PathRefusal, WalkEntry, WalkRefusal};
use frank_tool_trait::types::{AgentTool, BoxFuture};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::bash::ShellPolicy;
use crate::conflict::Conflicts;
use crate::device::Devices;
use crate::jobs::Jobs;

/// The resolved values a base tool reads from settings.
pub struct Config {
    pub bash: BashConfig,
    pub tools: ToolTuning,
    pub hosts: HostPlan,
    /// The base tools' names and read-only flags, which a tool filter reads.
    pub catalog: Catalog,
    /// Whether the run has the factory on, so a read of a playbook renders its factory blocks.
    pub factory: bool,
    /// Whether the run has online research on, so a playbook read renders its researchOnline blocks.
    pub research_online: bool,
}

/// The sandbox as the host's path policy. The sandbox owns its refusal; the host asks it through
/// this view, so `frank-machine` names no sandbox type.
pub struct SandboxPolicy<'a>(pub &'a Sandbox);

impl PathPolicy for SandboxPolicy<'_> {
    fn check(&self, rel: &str) -> Result<()> {
        self.0.check(rel)
    }

    fn check_write(&self, rel: &str) -> Result<()> {
        self.0.check_write(rel).map(|_| ())
    }
}

/// Where a device warning goes.
pub type Warn = Rc<dyn Fn(&str)>;

/// The index refuser: refuses the session index's own files. Shared by the walk closures, so `Arc`.
pub type Refuser = Arc<dyn PathRefusal + Send + Sync>;

/// The refuser the run mounted on its handles, or `None` when the run mounts none (then every path
/// passes, as the old host with no index did). The archive crate mounts the real one.
pub fn refuser<H>(host: &ToolHost<H>) -> Option<Refuser> {
    host.handles
        .get::<Refuser>()
        .map(|refuser| Arc::clone(&*refuser))
}

/// `Ok` when a tool may use `path`; the index refusal otherwise. `None` refuses nothing.
pub fn refuse(index: Option<&Refuser>, path: &Path) -> Result<()> {
    index.map_or(Ok(()), |index| index.refuse(path))
}

/// Whether the index refuses `path`, for the walk filters and the checks that answer with their own
/// message.
pub fn holds(index: Option<&Refuser>, path: &Path) -> bool {
    refuse(index, path).is_err()
}

/// The walk filter for one walk: `holds` answers for each entry, with the index state read when
/// the walk starts.
pub fn walk_holds(index: Option<&Refuser>) -> WalkRefusal {
    match index {
        None => Box::new(|_| false),
        Some(index) => index.walk_refusal(),
    }
}

/// What the walker's directory read already knows of `entry`.
pub fn walk_entry(entry: &ignore::DirEntry) -> WalkEntry<'_> {
    WalkEntry {
        path: entry.path(),
        ino: entry.ino(),
        file_type: entry.file_type(),
    }
}

/// The services and seams the base tools share.
pub struct Services {
    pub todo: TodoList,
    /// The session the checkpoint and context tools act on; `None` leaves those tools out.
    pub session: Option<Rc<RefCell<SessionManager>>>,
    pub jobs: Arc<Jobs>,
    pub devices: Rc<Devices>,
    pub conflicts: Arc<Conflicts>,
    pub shell: Option<Rc<ShellPolicy>>,
    /// The docs seam `docs://` reads through.
    pub docs: Option<Rc<dyn DocLookup>>,
    /// Address schemes a pack adds to `read`.
    pub schemes: Vec<Rc<dyn AddrScheme>>,
    /// The `webfetch` tool `read` hands a URL to.
    pub url_reader: Option<Rc<dyn AgentTool>>,
    pub summarizer: Option<Rc<dyn Summarizer>>,
    pub find_judge: Option<Rc<dyn QueryJudge>>,
    /// The messaging `write` answers an agent's child through.
    pub child_mail: Option<Rc<dyn ChildMail>>,
    /// The child lanes a `jobs` wait on a job also ends for, when its settled results arrive.
    pub lanes: Option<Rc<dyn LaneWatcher>>,
    /// The mail arrivals `jobs` waits on.
    pub mail: Option<Rc<dyn MailWatcher>>,
    /// Where a device warning goes.
    pub warn: Option<Warn>,
}

/// An address scheme a pack adds to `read`.
pub trait AddrScheme {
    fn name(&self) -> &'static str;
    fn source(&self, rest: &str) -> Result<Option<PathBuf>>;
    fn read<'a>(&'a self, rest: &'a str) -> BoxFuture<'a, Result<String>>;

    /// The file the bare canonical playbook address `path` names, when this scheme owns the run's
    /// playbooks. `read` offers a plain-file path here before its ordinary handling; `None` leaves
    /// that handling unchanged.
    fn playbook_path(&self, _path: &str) -> Option<PathBuf> {
        None
    }
}

/// The code outline `read summary` returns.
pub struct Folded {
    pub language: String,
    pub elided: usize,
    pub lines: Vec<String>,
    pub cache_hits: u64,
    pub cache_parses: u64,
}

/// Outlines a source file. `None` when no grammar is configured for `path`.
pub trait Summarizer {
    fn summarize(
        &self,
        path: &Path,
        text: &str,
        min_body_lines: u32,
        min_comment_lines: u32,
    ) -> Option<Folded>;
}

/// The model judge `find query` ranks files with.
pub trait QueryJudge {
    fn search<'a>(
        &'a self,
        query: &'a str,
        extra: &'a [String],
        files: Vec<(String, PathBuf)>,
        cancel: &'a CancellationToken,
        deadline: Option<std::time::Instant>,
    ) -> BoxFuture<'a, Result<String>>;
}

/// Sends a message to a child agent `write` addresses.
pub trait ChildMail {
    fn message_child<'a>(&'a self, id: &'a str, content: &'a str) -> BoxFuture<'a, Result<String>>;

    /// The lane store write failure count now; a caller takes it before its send and passes it to
    /// [`ChildMail::persisted`]. 0 by default.
    fn write_mark(&self) -> u64 {
        0
    }

    /// Resolves once the lane writes this mail queued for child `id` are stored: `Err` when one failed after `mark`.
    fn persisted(&self, _mark: u64, _id: &str) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// The mail a run receives, as `jobs` wait on it.
pub trait MailWatcher {
    fn pending(&self) -> bool;
    fn arrivals(&self) -> watch::Receiver<u64>;
}

/// What a base tool's `build` reads.
pub type Env<'a> = ToolEnv<'a, Config, Services>;

/// One base tool's registry entry.
pub type Entry = ToolEntry<Config, Services>;
