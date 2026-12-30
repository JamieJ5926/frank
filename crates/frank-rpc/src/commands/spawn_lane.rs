use std::collections::BTreeMap;

use frank_lanes::children::{ApprovalTarget, Revive, RoleRoute, WidthCap};
use frank_types::{ApprovalMode, Delegation, LaneTrigger, ThinkingLevel};
use serde::{Deserialize, Serialize};

use crate::protocol::*;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnLaneRequest {
    /// The text the lane starts with when `goal` is absent. A client that sends `goal` sets it to the
    /// same goal, which a daemon without [`LANE_BRIEF`] runs, since it ignores `goal`.
    pub task: String,
    /// The goal the daemon fills into the seat's launch brief when it admits the lane. A client sends
    /// it only to a daemon whose hello names [`LANE_BRIEF`]. Absent: `task` is the lane's text as it
    /// is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// When the spawner decided this lane should run, in epoch milliseconds. Absent from an
    /// older peer, and `None` for a lane with no queue: the archive then records
    /// `queued_at_ms = started_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at_ms: Option<i64>,
    pub target: LaneTarget,
    /// A lane that may edit files. A read-only lane shares the parent repo and its git refuses
    /// every mutating op.
    #[serde(default)]
    pub write: bool,
    /// Give a write lane its own git worktree on `frank/lane/<id>`. A write lane in a git repository gets
    /// one unless `shared`; `isolated` forces one; a lane that starts at a commit or resumes a worktree
    /// lane's session always gets one.
    #[serde(default)]
    pub isolated: bool,
    /// Let a write lane edit the `cwd` checkout itself instead of getting its own worktree. False by default.
    #[serde(default)]
    pub shared: bool,
    #[serde(default)]
    pub budget: LaneBudget,
    /// The id the spawning `task` call gave the child on its hub, and the name it is addressed by
    /// there. Absent for a lane the operator spawned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The spawn's idempotency key for every target: a repeat with a key the daemon has seen returns
    /// that lane and starts nothing. `frank lane spawn --key` sends it here; a task child keys by `agent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<(String, usize)>,
    /// The profile the spawning session pinned over `activeProfile`. Absent when the lane reads
    /// `activeProfile` as it builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The thinking level the lane runs at. Absent: the seat's level, else `defaultThinkingLevel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingLevel>,
    /// The approval mode the placing daemon resolved for the lane, so a placed lane runs under the
    /// controller's effective mode rather than the peer's own settings. Absent from an older peer:
    /// the lane then reads its own `tools.approvalMode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<ApprovalMode>,
    /// The priority level the lane's own build-slot calls run at, one of the `[priority.<level>]`
    /// names (`urgent`, `high`, `normal`, `low`, `background` by default). The daemon exports it to
    /// the lane's shell as `BUILD_PRIORITY`. Absent: the lane sets no `BUILD_PRIORITY`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    /// The model the lane runs, in the form `frank --model` takes. Absent: the seat's model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The per-seat model grants a root chat or `frank lane spawn` set for this tree, by seat.
    /// Absent when none was set.
    #[serde(default, rename = "modelGrants", skip_serializing_if = "BTreeMap::is_empty")]
    pub model_grants: BTreeMap<String, String>,
    /// The models and thinking level of every seat the placing machine loads, by seat, resolved under
    /// its own settings as it placed the lane. The lane and each helper it starts run these instead of
    /// what this machine sets for their seat; a model or level the spawn names still wins. Absent from
    /// every spawn that is not a placement, and from an older placer: the seat then resolves here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub role_routes: BTreeMap<String, RoleRoute>,
    /// The model chain the placing daemon resolved for the lane: the spawn's model first, then the
    /// seat's rows after it, in the seat's order. The placed lane walks it as its route, because the
    /// machine's own settings name no fallback rows. Empty when the spawn named its model
    /// or the placing seat named no rows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
    /// The delegable slot's scope and the width: line of a task child's brief. Absent for a lane the operator spawned, whose brief reads delegable: none with no width line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegable: Option<String>,
    /// The experiment the spawning `frank lane spawn --experiment` tagged the lane with. Absent when none was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<String>,
    /// The arm the spawning `frank lane spawn --arm` tagged the lane with. Absent when none was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arm: Option<String>,
    /// The plan the spawning `frank lane spawn --plan` tagged the lane with. Absent when none was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// What started the lane, as the client states it. The daemon uses it only for a lane that is no
    /// revive and no lane's child. Absent from an older client: the lane then has no recorded trigger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<LaneTrigger>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<String>,
    /// The `task.width` cap the spawning parent holds, which the daemon counts this lane against. Absent
    /// when the spawner states none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_cap: Option<WidthCap>,
    /// The reviewers: line of a task child's brief. Absent for a lane the operator spawned, when the list is empty, and when the child has no `task` tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewers: Option<String>,
    /// The `context` the spawning `task` call shares with its batch, rendered into the lane's brief as its `§ Context` section. Absent when the call gives none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// The delegation level of the parent that spawned this lane, so the child's own level can
    /// never sit above it. Absent for a lane with no `task`-call parent, and on a wire peer that
    /// sent none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<Delegation>,
    /// Whether the placing parent owns this lane's gate, so the lane's READY claim is a handoff
    /// to it rather than a landing claim the lane must gate itself. Absent (false) on a
    /// wire peer that sent none: the lane then gates its own claim.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gate_handoff: bool,
    /// Whether the lane is a result check's box, see `LaneSpawn::result_check`. Absent (false) on a wire peer that sent none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub result_check: bool,
    /// The owning chat's approval journal the lane's held calls write to, see `LaneSpawn::approval_target`. Absent on a wire peer that sent none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_target: Option<ApprovalTarget>,
    /// The spawning run's final built-in tool names. Absent when that run named no tool flag, so the
    /// lane keeps the tools its seat gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// The settled lane this spawn continues from its session file, and who revived it: `frank lane
    /// revive <id>` sends `operator`, the `task` tool's revive sends `task`. The daemon checks the
    /// source of an operator or task revive. Absent on every other spawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revive: Option<Revive>,
    /// The head this lane reviews or verifies, when the spawning call named one. Absent for every
    /// other spawn, so the daemon can refuse a second same-head same-model launch while it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_head: Option<String>,
    /// Where the lane's reports go: a session id the hub knows, or a file path (see [`is_report_file`]).
    /// Absent: the report goes to the lane's usual owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_to: Option<String>,
    /// The lane whose shell ran the spawn, from its `FRANK_LANE_OWNER`: a lane with no `parent`
    /// reports to it. Absent from an older client and from a shell that is no lane's, and the daemon
    /// then takes the lane whose worktree the spawn starts in. An older daemon ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starter: Option<String>,
    /// The directory of the caller whose `task` call spawned or revived the lane: a lane with no
    /// parent lane works on that directory's hub, so it and its caller reach each other from any
    /// `target` directory. A path of the machine that receives the request, so it is never sent on
    /// to a peer. Absent from every other caller and from an older one: the lane then uses the hub
    /// of its own directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_cwd: Option<std::path::PathBuf>,
    /// The trust choice of the `frank lane spawn` that sent the request: `--approve` is `true`,
    /// `--no-approve` is `false`, and `None` names neither. The lane's settings load under it, and its
    /// host generation is keyed by it. Absent from an older client: `None`, which keeps the stored trust decision or the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<bool>,
}

/// Whether a `--report-to` target names a file rather than a session: one holding a `/`, or starting
/// with `~` or `.`. Any other value is a session id.
pub fn is_report_file(target: &str) -> bool {
    target.contains('/') || target.starts_with('~') || target.starts_with('.')
}
