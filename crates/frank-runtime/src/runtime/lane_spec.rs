//! The seat and depth a daemon lane's chat is built for.

use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The seat and depth a daemon lane's chat is built for. `depth` is the lane's own depth; at
/// `task.maxRecursionDepth` the lane loses `task`. `lane` is the name the lane's calls are indexed
/// under, `<parent session id>#<child id>`, or the lane's own id for a lane no `task` call spawned.
#[derive(Clone)]
pub(super) struct LaneSpec<'a> {
    pub(super) seat: Option<&'a str>,
    /// The placed lane's carried route.
    pub(super) chain: Vec<String>,
    pub(super) depth: u16,
    pub(super) lane: Option<&'a str>,
    /// What started the lane, for its session header; `None` when none was recorded.
    pub(super) trigger: Option<frank_types::LaneTrigger>,
    /// The instant the spawner decided this lane should run; `None` when it was not queued.
    pub queued_at_ms: Option<i64>,
    pub(super) shell: Option<Rc<frank_tools::bash::ShellPolicy>>,
    pub(super) msg: Option<frank_tools_lanes::msg::Mount>,
    /// The board this lane answers on: the parent session that owns it and the lane's own id.
    pub(super) board: Option<(String, String)>,
    /// The `context` the spawning `task` call shared with every item of its batch. It becomes the
    /// child's `§ Context` prompt section, as the reference's `subagent-system-prompt.md` renders it.
    pub(super) context: Option<&'a str>,
    /// The journal the lane's job table is written to, so its background jobs outlive the process.
    pub(super) jobs_journal: Option<&'a Path>,
    /// The delegation level of the parent that spawned this lane. `None` for a lane with no
    /// `task`-call parent, which caps at nothing.
    pub(super) delegation: Option<frank_types::Delegation>,
    /// The caps the lane runs under, from its row. The tighter of these and the seat's `requests`
    /// and `wall_secs` is the lane's own limit.
    pub(super) budget: frank_lanes::children::SpawnBudget,
    /// The brief the lane was started with: its `Workers:` line narrows the seats the lane may spawn.
    pub(super) brief: &'a str,
    /// Whether this lane's parent owns its gate: true when the spawner's effective delegation level
    /// is `Delegate`. A lane with no parent information defaults to `false` (strict).
    pub(super) gate_handoff: bool,
    /// Whether this lane is a result check's box, confined by the OS box and asking no approval the box already gives.
    pub(super) result_check: bool,
    /// The owning chat's approval journal the lane's held calls write to, `None` when its spawner has no chat to ask.
    pub(super) approval_target: Option<frank_lanes::children::ApprovalTarget>,
    /// The name the lane's approval tickets are asked under: its label, or its id when it has none.
    pub(super) requester: &'a str,
    /// The commit the lane's worktree started at; `None` for a shared checkout. The `yield` tool reads it for ROUTINE.
    pub(super) start_head: Option<String>,
    /// The daemon's lane folder (`LaneWorkspace::lane_dir()`), `None` when the lane has none.
    pub(super) lane_folder: Option<PathBuf>,
}
