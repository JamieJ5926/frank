//! The bash tool: runs one shell command in a working directory and returns what it printed.
//! Output past the tool limits keeps its tail, and the full output goes to a spill file.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use frank_types::{Tool, ToolName};

use crate::env::{Entry, Env};
use crate::jobs::Jobs;
use frank_fmt::truncate::ToolLimits;
use frank_machine::host::HostBinding;
use frank_machine::host::bash_config::BashConfig;
use frank_sandbox::Sandbox;

pub const NAME: ToolName = ToolName::new("bash");

pub(crate) mod invoke;

use frank_tool_api::api::{Card, ToolDefinition, ToolEntry};

/// The `bash` prompt line. It names no search command: pi's line listed grep and find, and a lane read that as the way to search.
const BASH_SNIPPET: &str = "Execute bash commands.";

pub const ENTRY: Entry = ToolEntry {
    name: NAME,
    build,
    read_only: false,
    card: Card::NONE,
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(BashTool::new(
            &env.config.hosts.binding(NAME),
            env.limits,
            &env.config.bash,
            env.scratch_dir,
            env.host.services.jobs.clone(),
            env.async_threshold_secs,
            env.jobs_active,
            env.lane_without_yield,
            env.host.services.shell.clone(),
            env.sandbox,
        )),
        prompt_snippet: Some(BASH_SNIPPET),
    }))
}

pub mod config;
mod job;
mod live_tail;
mod minify;
mod output;
mod prepare;
pub(crate) mod pty;
mod remote;
pub(crate) mod reply;
pub(crate) mod service;
mod service_run;

pub use reply::suppressed_output_line;

/// What a chat's shell runs with: the environment its commands inherit, and the refusal one of
/// them answers before it runs.
///
/// The daemon gives a lane's chat a policy built from the lane's workspace, so a lane's commands
/// see the lane's git index, cargo target dir and scratch dir, and a read-only lane's mutating git is
/// refused. The op table stays in the lane workspace that owns it; this type only carries the
/// closure, so a chat outside a lane gets no policy and behaves as it always did.
pub struct ShellPolicy {
    pub env: Vec<(String, String)>,
    /// Names a shell must not inherit from Frank's own environment. A launcher can set one for a
    /// worktree of its own and hand it to every process it starts, so a lane's shell decides its
    /// git index itself and inherits none; an inherited one made git in one worktree write
    /// another worktree's index.
    pub unset: Vec<String>,
    /// `Some` when this chat's shell must refuse a command before it runs. The message is the
    /// refusal the tool answers with.
    pub refuse: Option<ShellRefusal>,
    /// Whether the lane may commit: the write grant `refuse` is built from. A run that cannot commit
    /// yields its `READY <sha>` as a report.
    pub write: bool,
    /// The lane's own session file, set once by the chat when the session exists. Every command the
    /// shell runs then sees it as `LAND_TRANSCRIPT`, so a lane's `tools/land-branch.sh --gate` checks
    /// its own report (A25) the way the auto-lander does.
    pub transcript: std::cell::OnceCell<PathBuf>,
}

/// The refusal a chat's shell answers one command line with: `Some(message)` refuses it. The second
/// argument is the directory the call starts in on this machine: `None` for a remote call, for a
/// `cwd` that does not resolve, and when a `GIT_*` variable can point git at another repository
/// (the call names it, or the shell is given it from the daemon's environment). Then the guard
/// reads no directory.
pub type ShellRefusal = Rc<dyn Fn(&str, Option<&Path>) -> Option<String>>;

pub struct BashTool {
    definition: Tool,
    /// The host a command runs on when a call names no guest of its own, and the directory it
    /// runs in.
    host: HostBinding,
    pub(crate) limits: ToolLimits,
    pub(crate) config: BashConfig,
    pub(crate) scratch_dir: PathBuf,
    pub(crate) jobs: Arc<Jobs>,
    async_threshold_secs: f64,
    jobs_active: bool,
    lane_without_yield: bool,
    shell: Option<Rc<ShellPolicy>>,
    sandbox: Sandbox,
    interceptor: Vec<(String, regex::Regex)>,
}

pub(crate) use self::output::Output;
pub(crate) use self::output::OutputBuffer;
pub(crate) use self::output::until;
