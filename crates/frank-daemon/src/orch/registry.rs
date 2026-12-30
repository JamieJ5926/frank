//! Lane registry: lifecycle, idle tracking, claims, and the durable row codec.
//!
//! Concurrency is not decided here. [`crate::orch::permit`] owns admission, and [`crate::orch::Orch`]
//! decides when a lane holds a permit.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use frank_lanes::children::{ApprovalTarget, Reviver, RoleRoute, WidthCap, one_line}; use frank_panel_wire::LaneTier;
use frank_rpc::protocol::LaneBudget;
use frank_rpc::remote::RemoteRow;
use frank_types::{JudgeTally, WorkflowVerdict};
use serde::{Deserialize, Serialize};

use super::accounting::CarriedTotals;
use super::budget::Budget;
use super::lane_seq;

mod children;
mod worktree;
pub use worktree::worktree_kept;
pub(crate) use report::{report_clip, report_field_is_body};
use report::report_field_clip;

/// The directory beside `lanes.tsv` that holds the `context` a lane was admitted with, one file per
/// lane id. Not a column: a context runs to many KB, and the roster file is rewritten whole and its
/// rows are copied into every lane list. An older daemon ignores the directory.
const CONTEXT_DIR: &str = "context";

/// The `context` each lane's spawn gave it, for every later build of its chat.
pub(super) struct Contexts {
    dir: PathBuf,
    /// The writes and removals the files do not show yet, queued or failed, so a read never races
    /// the queued one. `None` is a removal.
    unwritten: Arc<Mutex<Unwritten>>,
}

type Unwritten = BTreeMap<String, Option<String>>;

fn lock_unwritten(unwritten: &Mutex<Unwritten>) -> MutexGuard<'_, Unwritten> {
    unwritten.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Contexts {
    pub(super) fn new(store: &std::path::Path) -> Self {
        Self { dir: store.join(CONTEXT_DIR), unwritten: Arc::default() }
    }

    /// Keeps `text` as `lane`'s context and queues its owner-only file on the orch writer. With no
    /// `text`, queues the removal of the file an older lane of this id left.
    pub(super) fn record(&self, lane: &str, text: Option<String>) {
        let path = self.dir.join(lane);
        let (job_lane, unwritten) = (lane.to_owned(), Arc::clone(&self.unwritten));
        // Ahead of the submit: the job drops the entry once the file shows it.
        lock_unwritten(&self.unwritten).insert(lane.to_owned(), text.clone());
        let submitted = super::orch_writer().submit(move || {
            let written = match &text {
                Some(text) => frank_fs::durable_write::atomic_replace_private(&path, text.as_bytes())
                    .map_err(|err| format!("{err:#}")),
                None => match std::fs::remove_file(&path) {
                    Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
                    _ => Ok(()),
                },
            };
            match written {
                Ok(()) => {
                    lock_unwritten(&unwritten).remove(&job_lane);
                }
                Err(err) => eprintln!("frank-daemon: lane context write failed for {job_lane}: {err}"),
            }
        });
        if submitted.is_err() {
            eprintln!("frank-daemon: lane context write failed for {lane}: orch writer thread is gone");
        }
    }

    /// `lane`'s context. `None` for a lane spawned with none, or by a daemon that did not keep it.
    pub(super) fn get(&self, lane: &str) -> Option<String> {
        if let Some(text) = lock_unwritten(&self.unwritten).get(lane) {
            return text.clone();
        }
        let path = self.dir.join(lane);
        match std::fs::read_to_string(&path) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                eprintln!("frank-daemon: cannot read {}: {err}", path.display());
                None
            }
        }
    }
}

/// Lifecycle state of one lane: [`frank_types::LaneState`], the one type the roster, the
/// durable row and the wire all speak. Its `Budget` is a lane that ended on a spent seat budget.
pub use frank_types::LaneState;

/// Idle tracking state independent of the lane's lifecycle state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IdleState {
    #[default]
    Untracked,
}

/// Refusal from spawning a lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnError {
    AtCapacity { cap: usize },
    Duplicate(String),
    ParentGone(String),
    SelfRecursion(String),
    DepthExceeded { depth: u16, max: u16 },
    UnknownSeat(String, Option<String>),
    NoDefaultModel(String),
    Store(String),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnError::AtCapacity { cap } => write!(f, "lane cap reached ({cap} in flight)"),
            SpawnError::Duplicate(id) => write!(f, "lane already exists: {id}"),
            SpawnError::ParentGone(id) => write!(f, "parent lane is unavailable: {id}"),
            SpawnError::SelfRecursion(id) => write!(f, "lane cannot spawn its own seat: {id}"),
            SpawnError::DepthExceeded { depth, max } => {
                write!(f, "lane depth {depth} exceeds ceiling {max}")
            }
            SpawnError::UnknownSeat(seat, None) => {
                write!(f, "unknown seat: {seat}; {}", frank_loader::seed::INIT_HINT)
            }
            SpawnError::UnknownSeat(seat, Some(reason)) => {
                write!(
                    f,
                    "unknown seat: {seat}; {reason}; {}",
                    frank_loader::seed::INIT_HINT
                )
            }
            SpawnError::NoDefaultModel(_) if frank_settings::safe::active() => {
                f.write_str(frank_settings::safe::NO_SAFE_MODEL)
            }
            SpawnError::NoDefaultModel(text) => f.write_str(text),
            SpawnError::Store(message) => write!(f, "lane store write failed: {message}"),
        }
    }
}

impl std::error::Error for SpawnError {}

/// Outcome of [`crate::orch::Orch::claim`]: exactly one worker owns a claimed lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    Granted,
    Unknown,
    Busy,
    Terminal,
    AtCapacity,
}

/// Outcome of [`crate::orch::Orch::rearm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rearm {
    Rearmed,
    Unknown,
    Busy,
    /// The lane is still `Running`, so there is nothing to re-arm.
    NotTerminal,
    AtCapacity,
    /// The tree refused the lane's slot (the live-lane cap or a parent rule). The lane stays as it was.
    TreeRefused(SpawnError),
}

/// A settled lane's report mail that has not yet reached the parent's inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailOwed {
    pub to: String,
    pub dir: PathBuf,
    pub text: String,
    pub since_ms: u64,
}

/// The hub directory and starter settled for a top lane at its admission (`settle_mail_home`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailHome {
    pub dir: PathBuf,
    /// The lane the report goes to while it receives mail.
    pub starter: Option<String>,
}

/// One tracked lane. Every field except `active`, `idle` and `settles` round-trips through the durable row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    pub id: String,
    /// The name the spawn gave the lane (the `task` item's name, `frank lane spawn --label`). Absent
    /// when none was given, and on a row an older daemon wrote.
    pub label: Option<String>,
    pub state: LaneState,
    pub seat: String,
    pub model: Option<String>,
    /// The lane's effective thinking level after clamping, as `ThinkingLevel::name()`. Absent when
    /// the lane's model has no reasoning, and until the lane's chat is built.
    pub thinking: Option<String>,
    /// The grand total the lane spent: input, output, cache reads and cache writes.
    pub tokens: Option<u64>,
    /// Prompt tokens the provider had not cached. Absent on a lane the split was never metered for.
    pub input_tokens: Option<u64>,
    /// The reply's own tokens.
    pub output_tokens: Option<u64>,
    /// Prompt tokens the provider served from its cache.
    pub cached_tokens: Option<u64>,
    pub cost_micros: Option<u64>,
    pub action: String,
    /// Where the lane runs and why, as `placed=<machine or local> why=<why>`. Empty on a row an older
    /// daemon wrote.
    pub placed: String,
    pub error: Option<String>,
    pub report: Option<String>,
    pub budget: Budget,
    pub parent: Option<String>,
    /// The lane's session file. Absent until the lane's chat is built, and on a row an older
    /// daemon wrote.
    pub transcript: Option<PathBuf>,
    pub depth: u16,
    /// A live worker owns this lane; not persisted.
    pub active: bool,
    /// Not persisted: idle is a runtime property.
    pub idle: IdleState,
    /// The retry key a remote-shaped spawn carried. A repeat of that spawn finds this lane by it.
    /// Absent on a lane started without one, and on a row an older daemon wrote.
    pub key: Option<String>,
    /// The branch a write lane commits to. Absent for a read-only lane and on an older row.
    pub branch: Option<String>,
    /// The last commit that branch was seen at.
    pub head: Option<String>,
    /// The commit the lane's branch started on, recorded once at allocation; not in the row, it lives in the sidecar.
    pub start_head: Option<String>,
    /// The directory the lane runs in, so a daemon that comes up after a crash can continue it.
    /// Absent on a row an older daemon wrote.
    pub cwd: Option<PathBuf>,
    /// The directory of the `task` caller that spawned or revived the lane, whose hub a lane with no
    /// parent lane works on (`mail_home`). Absent on every other lane, and on a row an older daemon wrote.
    pub hub_cwd: Option<PathBuf>,
    /// The main checkout the lane's cwd belongs to, resolved once when the lane is created and kept
    /// with it. Absent on a job row, on a lane with no cwd, and on a row an older daemon wrote.
    pub project: Option<PathBuf>,
    /// True for a lane that may edit files, in its own worktree or its parent's checkout, so a
    /// resumed lane keeps the capability it had. A row an older daemon wrote reads as read-only.
    pub write: bool,
    /// True for a `--shared` lane: it runs in its parent's checkout and has no worktree or branch of
    /// its own, so a restart resumes it there. A row an older daemon wrote reads it from its placement note.
    pub shares_checkout: bool,
    /// The session whose `task` call spawned the lane. A resumed lane acts on that session's board
    /// and its report is addressed there, as the lane's own `task` call would have collected it.
    /// Absent on a lane an operator spawned and on a row an older daemon wrote.
    pub session: Option<String>,
    /// Set on a row that mirrors a lane running on another machine.
    pub remote: Option<Remote>,
    /// The verdict the workflow check recorded when the lane settled. Absent before settle and on a
    /// row an older daemon wrote.
    pub workflow: Option<WorkflowVerdict>,
    /// Unix seconds when the lane settled. Absent before settle, cleared on re-arm, and on a row an
    /// older daemon wrote.
    pub settled_at: Option<u64>,
    /// Unix seconds when the lane was admitted. Absent on a row an older daemon wrote.
    pub started_at: Option<u64>,
    /// The built-in tool names the spawning run was offered when it named a tool flag. A resumed
    /// lane is cut to them again. Absent on a lane spawned by a run that named none, and on a row
    /// an older daemon wrote.
    pub tool_ceiling: Option<Vec<String>>,
    /// The lane id this lane continues: set on every revive that names its source lane (auto, operator or task); `revived_by` says which. Absent on a lane no revive made, and on a row an older daemon wrote.
    pub revived_from: Option<String>,
    /// Who revived the lane, set with `revived_from`. A `Task` revive sets both; `revived_from` alone
    /// does not tell it from an auto or operator revive. Absent on a row an older daemon wrote.
    pub revived_by: Option<Reviver>,
    /// The model the spawn named, before any fallback or seat resolution overwrote `model`. Absent on a lane the spawn left to the seat, and on a row an older daemon wrote.
    pub launch_model: Option<String>,
    /// The per-seat model grants a root chat or `frank lane spawn` set for this tree, by seat.
    /// Empty on a lane no spawn granted one, and on a row an older daemon wrote.
    pub model_grants: BTreeMap<String, String>,
    /// The route of each seat, by seat, that the machine which placed this lane's tree resolved, so a
    /// helper, a revive and a restart run them instead of this machine's settings for the seat. Empty on
    /// a lane of a tree that started here, and on a row an older daemon wrote.
    pub role_routes: BTreeMap<String, RoleRoute>,
    /// The route a placed lane walks: the spawn's model first, then the seat's rows the placing
    /// daemon resolved. Empty for every other lane, whose chat resolves its route from its seat.
    /// Survives a restart, so a placed lane that resumes keeps its fallbacks.
    pub chain: Vec<String>,
    /// The rows of `chain` this machine's seat named when the lane started: the only ones a later
    /// revive drops once the seat no longer names them. Empty on a lane with no chain, on a row an
    /// older daemon wrote and when the settings did not load.
    pub seat_named: Vec<String>,
    /// The settle judge's tally over the brief's acceptance bullets, set once the judge scores the
    /// lane. Absent before then and on a row an older daemon wrote.
    pub judge: Option<JudgeTally>,
    /// The `task.width` cap this lane holds for its own children, from the spawn that admitted it.
    /// Absent on a lane with no cap and on a row an older daemon wrote.
    pub width_cap: Option<WidthCap>,
    /// Unix seconds when a daemon restart marked this lane a casualty. Absent on a lane no restart
    /// settled and on a row an older daemon wrote.
    pub casualty_at: Option<u64>,
    /// The playbook the lane's brief named, without its `.md`, set when the lane is admitted. A
    /// revive keeps its origin's. Absent when the brief names none, and on a row an older daemon wrote.
    pub playbook: Option<String>,
    /// The deliverable kind the brief's `deliverable:` line named (`code`, `research`, ...). Absent when
    /// the brief names none, and on a row an older daemon wrote. A revive keeps its origin's.
    pub deliverable: Option<String>,
    /// The priority level the spawn named (`frank lane spawn --priority`), as the settings name it. A
    /// revive keeps its origin's. Absent when none was named, and on a row an older daemon wrote.
    pub priority: Option<String>,
    /// The profile the spawn pinned (`frank lane spawn --profile`, or the parent's pinned profile for
    /// a task child). Absent when none was pinned, and on a row an older daemon wrote.
    pub profile: Option<String>,
    /// The trust choice the spawn carried: `--approve` is `true`, `--no-approve` is `false`. Kept so a
    /// resumed or revived lane loads its project under the same choice. Absent when the spawn gave neither,
    /// and on a row an older daemon wrote.
    pub trust: Option<bool>,
    /// The approval mode the spawn carried, kept so a resumed or revived lane runs under the same
    /// mode it was placed with. Absent when none was carried, and on a row an older daemon wrote.
    pub approval_mode: Option<frank_types::ApprovalMode>,
    pub review_head: String, pub tier: LaneTier, // from its seat at admission; `worker` on an older daemon's row
    /// Not on the row: the `handoff.tsv` sidecar holds it (see `handoff.rs`); decode reads `false`, load fills it.
    pub gate_handoff: bool,
    /// Whether the lane is a result check's box: confined by the OS box, with its approvals asked by the box rules.
    /// A column after `mail_home`, `box` when set; absent on a row an older daemon wrote, which reads as false.
    pub result_check: bool,
    /// The owning chat's approval journal the lane's held calls write to, so a resumed or revived lane
    /// keeps it. Two columns after `box`; absent on a row an older daemon wrote.
    pub approval_target: Option<ApprovalTarget>,
    /// Set with the settle's row write and cleared once the hub send returns, so a start can post what a
    /// kill left unsent. Absent on a lane that owes none, and on a row an older daemon wrote.
    pub mail_owed: Option<MailOwed>,
    /// The caps `frank lane budget` set on this lane, as it named them; empty when it set none and on a row
    /// an older daemon wrote. `budget` holds the caps in force. A revive takes these over, and a `requests`
    /// or `wallSecs` here replaces the seat's own limit instead of being tightened by it.
    pub set_budget: LaneBudget,
    /// The `--report-to` target the lane was spawned with, a file or a session, so a lane resumed or
    /// revived after a restart still reports there. Absent when none was given, and on a row an older
    /// daemon wrote.
    pub report_to: Option<String>,
    /// Kept so a restart does not work the answer out again from `cwd`, which forgets the starter of a
    /// lane that runs in the project. Absent on a lane whose directory is the answer, on a lane with a
    /// parent or `hub_cwd`, and on a row an older daemon wrote.
    pub mail_home: Option<MailHome>,
    /// Columns past the 62 this build writes, from a newer daemon's row, kept verbatim; empty on rows this build writes.
    pub extra_fields: Vec<String>,
    /// Not persisted: counts this lane's settles in this daemon run. A settle judge tallies against
    /// the count it was spawned under, so a tally from an earlier settle is dropped.
    pub settles: u32,
}

/// What this daemon holds about a lane another machine runs: the wire view, and the checkout here
/// the lane's base came from, which its branch is fetched into. The checkout is a path of this
/// machine's registry and never goes on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    #[serde(flatten)]
    pub row: RemoteRow,
    pub source: PathBuf,
    /// The directory the lane's transcript is copied into when the lane ends.
    pub transcripts: PathBuf,
    /// The machine has reported this lane ended. Until then the lane still counts against its machine's slots, even when the daemon lost it or cancelled it locally.
    #[serde(default = "remote_ended_default")]
    pub ended: bool,
    /// The totals of the legs this mirror followed before its current peer lane. Every replace
    /// of the row's total adds them. Absent on a row an older daemon wrote, where it is zero.
    #[serde(default)]
    pub carried: CarriedTotals,
    /// When this mirror first saw its lane waiting on an outage its machine holds (unix milliseconds):
    /// `remote.followWaitSecs` is counted from it, and cleared once the lane is no longer waiting. Absent
    /// on a row an older daemon wrote, and when the lane is not waiting.
    #[serde(default)]
    pub waiting_since_ms: Option<u64>,
    /// The machine answered and no longer holds the lane. A lost lane that is gone has no result to
    /// wait for, so its row is no longer pinned for one. Written only by the mirror that asked.
    #[serde(default)]
    pub gone: bool,
}

/// Rows written before the flag existed are treated as ended, so a settled row from an older
/// daemon holds no slot; a running one still counts through its state.
fn remote_ended_default() -> bool {
    true
}

/// The kind a lane's report template is keyed by: its deliverable when the brief names one, else
/// its playbook's file stem.
pub fn report_kind(deliverable: Option<&str>, playbook: Option<&str>) -> Option<String> {
    deliverable.or(playbook).map(str::to_owned)
}

/// The fewest fields a row may have: rows written before the cwd and token columns have 16 fields.
const LEGACY_FIELD_COUNT: usize = 16;
impl Lane {
    /// Whether the daemon start that followed a crash settled this lane. See
    /// [`frank_rpc::protocol::restart_stopped`].
    pub fn stopped_by_restart(&self) -> bool {
        frank_rpc::protocol::restart_stopped(self.state, self.error.as_deref())
    }

    /// Whether a `task` tool revive made this lane.
    pub fn is_task_revive(&self) -> bool {
        self.revived_by == Some(Reviver::Task)
    }

    /// One tab-separated row, no trailing newline.
    pub fn encode(&self) -> String {
        let fields = [
            escape(&self.id),
            opt_text(self.parent.as_deref()),
            self.depth.to_string(),
            escape(&self.seat),
            opt_text(self.model.as_deref()),
            self.state.as_str().to_owned(),
            opt_num(self.tokens),
            opt_num(self.cost_micros),
            escape(&self.action),
            opt_text(self.error.as_deref()),
            opt_text(self.report.as_deref()),
            opt_num(self.budget.max_requests),
            opt_num(self.budget.max_input_tokens),
            opt_num(self.budget.max_output_tokens),
            opt_num(self.budget.max_usd_micros),
            opt_num(
                self.budget
                    .max_wall
                    .map(|wall| u64::try_from(wall.as_nanos()).unwrap_or(u64::MAX)),
            ),
            opt_text(
                self.transcript
                    .as_deref()
                    .map(|path| path.to_string_lossy())
                    .as_deref(),
            ),
            opt_text(self.key.as_deref()),
            opt_text(self.branch.as_deref()),
            opt_text(self.head.as_deref()),
            opt_text(
                self.remote
                    .as_ref()
                    .and_then(|remote| serde_json::to_string(remote).ok())
                    .as_deref(),
            ),
            opt_text(
                self.cwd
                    .as_deref()
                    .map(|path| path.to_string_lossy())
                    .as_deref(),
            ),
            opt_text(self.write.then_some("write")),
            opt_text(self.session.as_deref()),
            opt_num(self.input_tokens),
            opt_num(self.output_tokens),
            opt_num(self.cached_tokens),
            opt_text(self.label.as_deref()),
            opt_text(
                self.workflow
                    .as_ref()
                    .and_then(|verdict| serde_json::to_string(verdict).ok())
                    .as_deref(),
            ),
            opt_text(
                self.tool_ceiling
                    .as_ref()
                    .and_then(|ceiling| serde_json::to_string(ceiling).ok())
                    .as_deref(),
            ),
            opt_num(self.budget.max_account_usage.map(u64::from)),
            opt_text(self.revived_from.as_deref()),
            opt_text(self.launch_model.as_deref()),
            opt_text(
                self.judge
                    .as_ref()
                    .and_then(|tally| serde_json::to_string(tally).ok())
                    .as_deref(),
            ),
            opt_text(
                self.width_cap
                    .as_ref()
                    .map(|cap| format!("{}:{}", cap.key, cap.count))
                    .as_deref(),
            ),
            opt_num(self.casualty_at),
            escape(&self.placed),
            opt_text(
                self.revived_by
                    .and_then(|by| serde_json::to_string(&by).ok())
                    .as_deref(),
            ),
            opt_num(self.settled_at),
            opt_text(
                self.project
                    .as_deref()
                    .map(|path| path.to_string_lossy())
                    .as_deref(),
            ),
            opt_text(self.playbook.as_deref()),
            opt_text(self.profile.as_deref()),
            opt_text(
                (!self.chain.is_empty())
                    .then(|| serde_json::to_string(&self.chain).ok())
                    .flatten()
                    .as_deref(),
            ),
        ];
        // The thinking level, shared-checkout flag, priority, approval mode, review head, tier and start time are always written last; a missing value is the `n` field.
        let mut line = fields.join("\t"); line.push('\t');
        line.push_str(&opt_text(self.thinking.as_deref()));
        line.push('\t');
        line.push_str(&opt_text(self.shares_checkout.then_some("shares")));
        line.push('\t');
        line.push_str(&opt_text(self.priority.as_deref()));
        line.push('\t');
        line.push_str(&opt_text(self.approval_mode.map(|mode| mode.as_str())));
        line.push('\t');
        line.push_str(&escape(&self.review_head));
        line.push('\t');
        line.push_str(self.tier.as_str());
        line.push('\t');
        line.push_str(&opt_num(self.started_at));
        line.push('\t');
        line.push_str(&opt_text(self.deliverable.as_deref()));
        line.push('\t');
        line.push_str(&opt_text(
            (!self.model_grants.is_empty())
                .then(|| serde_json::to_string(&self.model_grants).ok())
                .flatten()
                .as_deref(),
        ));
        line.push('\t');
        line.push_str(&opt_text(
            self.mail_owed
                .as_ref()
                .and_then(|owed| serde_json::to_string(owed).ok())
                .as_deref(),
        ));
        line.push('\t');
        line.push_str(&opt_text(
            self.hub_cwd
                .as_deref()
                .map(|path| path.to_string_lossy())
                .as_deref(),
        ));
        line.push('\t');
        line.push_str(&opt_text(
            (!self.seat_named.is_empty())
                .then(|| serde_json::to_string(&self.seat_named).ok())
                .flatten()
                .as_deref(),
        ));
        line.push('\t');
        line.push_str(&opt_text(
            (self.set_budget != LaneBudget::default())
                .then(|| serde_json::to_string(&self.set_budget).ok())
                .flatten()
                .as_deref(),
        ));
        line.push('\t');
        line.push_str(&opt_text(self.report_to.as_deref()));
        line.push('\t');
        line.push_str(&opt_text(
            self.mail_home
                .as_ref()
                .and_then(|home| serde_json::to_string(home).ok())
                .as_deref(),
        ));
        line.push('\t');
        line.push_str(&opt_text(self.result_check.then_some("box")));
        line.push('\t');
        line.push_str(&opt_text(
            self.approval_target
                .as_ref()
                .map(|target| target.dir.to_string_lossy())
                .as_deref(),
        ));
        line.push('\t');
        line.push_str(&opt_text(
            self.approval_target
                .as_ref()
                .map(|target| target.session.as_str()),
        ));
        line.push('\t');
        line.push_str(&opt_text(
            (!self.role_routes.is_empty())
                .then(|| serde_json::to_string(&self.role_routes).ok())
                .flatten()
                .as_deref(),
        ));
        line.push('\t');
        line.push_str(&opt_text(self.trust.map(|trust| if trust { "trust" } else { "distrust" })));
        for field in &self.extra_fields { line.push('\t'); line.push_str(field); }
        line
    }

    /// Parse one row written by [`Self::encode`]. `None` for any malformed row.
    pub fn decode(line: &str) -> Option<Lane> {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < LEGACY_FIELD_COUNT { return None; } // newer daemon's row: decode the known prefix, ignore the rest
        let mut it = fields.into_iter();
        let id = unescape(it.next()?)?;
        let parent = opt_text_field(it.next()?)?;
        let depth: u16 = it.next()?.parse().ok()?;
        let seat = unescape(it.next()?)?;
        let model = opt_text_field(it.next()?)?;
        let state = LaneState::from_word(it.next()?);
        let tokens = opt_num_field(it.next()?)?;
        let cost_micros = opt_num_field(it.next()?)?;
        let action = unescape(it.next()?)?;
        let mut error = opt_text_field(it.next()?)?;
        if state == LaneState::Failed
            && error.as_deref().is_none_or(|text| text.trim().is_empty())
        {
            error = Some(one_line(""));
        }
        let report = report_field_clip(it.next()?)?;
        let budget = Budget {
            max_requests: opt_num_field(it.next()?)?,
            max_input_tokens: opt_num_field(it.next()?)?,
            max_output_tokens: opt_num_field(it.next()?)?,
            max_usd_micros: opt_num_field(it.next()?)?,
            max_wall: opt_num_field(it.next()?)?.map(Duration::from_nanos),
            ..Budget::default()
        };
        let transcript = match it.next() {
            Some(field) => opt_text_field(field)?.map(PathBuf::from),
            None => None,
        };
        let key = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let branch = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let head = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let remote = match it.next() {
            Some(field) => opt_text_field(field)?
                .map(|json| serde_json::from_str::<Remote>(&json))
                .transpose()
                .ok()?,
            None => None,
        };
        let cwd = match it.next() {
            Some(field) => opt_text_field(field)?.map(PathBuf::from),
            None => None,
        };
        let write = match it.next() {
            Some(field) => opt_text_field(field)?.is_some(),
            None => false,
        };
        let session = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let input_tokens = match it.next() {
            Some(field) => opt_num_field(field)?,
            None => None,
        };
        let output_tokens = match it.next() {
            Some(field) => opt_num_field(field)?,
            None => None,
        };
        let cached_tokens = match it.next() {
            Some(field) => opt_num_field(field)?,
            None => None,
        };
        let label = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let workflow = match it.next() {
            Some(field) => opt_text_field(field)?
                .map(|json| serde_json::from_str::<WorkflowVerdict>(&json))
                .transpose()
                .ok()?,
            None => None,
        };
        let tool_ceiling = match it.next() {
            Some(field) => opt_text_field(field)?
                .map(|json| serde_json::from_str::<Vec<String>>(&json))
                .transpose()
                .ok()?,
            None => None,
        };
        let max_account_usage = match it.next() {
            Some(field) => opt_num_field(field)?.map(u32::try_from).transpose().ok()?,
            None => None,
        };
        let revived_from = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let launch_model = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let judge = match it.next() {
            Some(field) => opt_text_field(field)?
                .map(|json| serde_json::from_str::<JudgeTally>(&json))
                .transpose()
                .ok()?,
            None => None,
        };
        let width_cap = match it.next() {
            Some(field) => match opt_text_field(field)? {
                Some(text) => {
                    let (key, count) = text.rsplit_once(':')?;
                    Some(WidthCap {
                        key: key.to_owned(),
                        count: count.parse().ok()?,
                    })
                }
                None => None,
            },
            None => None,
        };
        let casualty_at = match it.next() {
            Some(field) => opt_num_field(field)?,
            None => None,
        };
        let placed = match it.next() {
            Some(field) => unescape(field)?,
            None => String::new(),
        };
        let revived_by = match it.next() {
            Some(field) => opt_text_field(field)?
                .map(|json| serde_json::from_str::<Reviver>(&json))
                .transpose()
                .ok()?,
            None => None,
        };
        let settled_at = match it.next() {
            Some(field) => opt_num_field(field)?,
            None => None,
        };
        let project = match it.next() {
            Some(field) => opt_text_field(field)?.map(PathBuf::from),
            None => None,
        };
        let playbook = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let profile = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        // `chain` follows `profile`, and a row written before it has the thinking level in that
        // column instead. A chain is JSON; a level never parses as one, so the two are told apart
        // and an old row keeps its thinking level.
        let (mut chain, mut thinking) = (Vec::new(), None);
        if let Some(field) = it.next() {
            match opt_text_field(field)? {
                Some(text) => match serde_json::from_str::<Vec<String>>(&text) {
                    Ok(parsed) => {
                        chain = parsed;
                        thinking = match it.next() {
                            Some(field) => opt_text_field(field)?,
                            None => None,
                        };
                    }
                    Err(_) => thinking = Some(text),
                },
                None => {
                    thinking = match it.next() {
                        Some(field) => opt_text_field(field)?,
                        None => None,
                    };
                }
            }
        }
        // The shared-checkout flag is the last column. A row an older daemon wrote has none, and its
        // placement note says whether the lane shares its parent's checkout.
        let shares_checkout = match it.next() {
            Some(field) => opt_text_field(field)?.is_some(),
            None => placed.contains("it shares the parent's checkout"),
        };
        let priority = match it.next() {
            Some(field) => opt_text_field(field)?,
            None => None,
        };
        let approval_mode = match it.next() {
            // An unknown stored name (a mode a newer build wrote, or a hand edit) reads as absent,
            // never as the most permissive mode: the lane then re-resolves from settings.
            Some(field) => opt_text_field(field)?.and_then(|name| frank_types::ApprovalMode::known(&name)),
            None => None,
        };
        let review_head = match it.next() {
            Some(field) => unescape(field)?,
            None => String::new(),
        };
        // The tier and start time follow `review_head`; a row main wrote before the tier column has the start time first, and one ending at `review_head` reads both as absent.
        let tail: Vec<String> = it.map(str::to_owned).collect(); let parsed = tail.first().and_then(|field| unescape(field).and_then(|name| LaneTier::from_name(&name))); // raw word, not opt-encoded (see encode)
        // The deliverable follows `started_at`; a row before it has no such column, and reads as absent.
        // The owning chat's journal: a directory and a session, both or neither. A row an older daemon wrote
        // has no such columns, and reads as no target.
        let approval_target = match parsed {
            Some(_) => match (tail.get(11), tail.get(12)) {
                (Some(dir), Some(session)) => match (opt_text_field(dir)?, opt_text_field(session)?) {
                    (Some(dir), Some(session)) => Some(ApprovalTarget { dir: PathBuf::from(dir), session }),
                    _ => None,
                },
                _ => None,
            },
            None => None,
        };
        // The trust choice follows `role_routes`: the word `trust` or `distrust`. A missing or unknown word reads as
        // no choice, which keeps the stored trust decision or the default.
        let trust = match parsed {
            Some(_) => tail
                .get(14)
                .and_then(|field| opt_text_field(field).flatten())
                .and_then(|word| match word.as_str() {
                    "trust" => Some(true),
                    "distrust" => Some(false),
                    _ => None,
                }),
            None => None,
        };
        let (tier, started_at, deliverable, model_grants, mail_owed, hub_cwd, seat_named, set_budget, report_to, mail_home, result_check, role_routes, extra_fields) = match parsed {
            Some(tier) => (tier, match tail.get(1) { Some(field) => opt_num_field(field)?, None => None }, match tail.get(2) { Some(field) => opt_text_field(field)?, None => None }, match tail.get(3) {
                Some(field) => opt_text_field(field)?
                    .map(|json| serde_json::from_str::<BTreeMap<String, String>>(&json))
                    .transpose()
                    .ok()?
                    .unwrap_or_default(),
                None => BTreeMap::new(),
            }, tail.get(4)
                .and_then(|field| opt_text_field(field).flatten())
                .and_then(|json| serde_json::from_str::<MailOwed>(&json).ok()), // a bad mark drops the mail, not the row
                match tail.get(5) { Some(field) => opt_text_field(field)?.map(PathBuf::from), None => None },
                tail.get(6)
                    .and_then(|field| opt_text_field(field).flatten())
                    .and_then(|json| serde_json::from_str::<Vec<String>>(&json).ok())
                    .unwrap_or_default(), // a bad record keeps the whole chain, not drops the row
                tail.get(7)
                    .and_then(|field| opt_text_field(field).flatten())
                    .and_then(|json| serde_json::from_str::<LaneBudget>(&json).ok())
                    .unwrap_or_default(),
                match tail.get(8) { Some(field) => opt_text_field(field)?, None => None },
                tail.get(9)
                    .and_then(|field| opt_text_field(field).flatten())
                    .and_then(|json| serde_json::from_str::<MailHome>(&json).ok()), // a bad value drops the answer, not the row
                tail.get(10).and_then(|field| opt_text_field(field).flatten()).is_some(),
                tail.get(13)
                    .and_then(|field| opt_text_field(field).flatten())
                    .and_then(|json| serde_json::from_str::<BTreeMap<String, RoleRoute>>(&json).ok())
                    .unwrap_or_default(), // a bad value drops the routes, not the row
                tail.get(15..).map(|rest| rest.to_vec()).unwrap_or_default()),
            // pre-tier row: tail[0] is started_at as `opt_num` wrote it, and the rest are extra_fields; a missing column likewise reads as `worker`
            None => (LaneTier::Worker, match tail.first() { Some(field) => opt_num_field(field)?, None => None }, None, BTreeMap::new(), None, None, Vec::new(), LaneBudget::default(), None, None, false, BTreeMap::new(), tail.get(1..).map(|rest| rest.to_vec()).unwrap_or_default()),
        };
        let gate_handoff = false; // not a column: `Orch::load` fills it (sidecar / parent derivation)
        Some(Lane {
            id,
            label,
            state,
            seat,
            model,
            tokens,
            input_tokens,
            output_tokens,
            cached_tokens,
            cost_micros,
            action,
            error,
            report,
            budget: Budget {
                max_account_usage,
                ..budget
            },
            transcript,
            parent,
            depth,
            active: false,
            idle: IdleState::Untracked,
            key,
            branch,
            head,
            start_head: None,
            cwd,
            hub_cwd,
            project,
            write,
            session,
            remote,
            workflow,
            tool_ceiling,
            revived_from,
            revived_by,
            launch_model,
            model_grants,
            role_routes,
            mail_owed,
            set_budget,
            report_to,
            mail_home,
            chain,
            seat_named,
            judge,
            width_cap,
            casualty_at,
            settled_at,
            placed,
            playbook,
            deliverable,
            priority,
            profile,
            trust,
            approval_mode,
            review_head, tier, gate_handoff, result_check, approval_target, extra_fields, thinking, // tier appended after review_head
            shares_checkout,
            started_at,
            settles: 0,
        })
    }
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
    out
}

fn unescape(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next()? {
            't' => out.push('\t'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            '\\' => out.push('\\'),
            _ => return None,
        }
    }
    Some(out)
}

fn opt_text(value: Option<&str>) -> String {
    match value {
        None => "n".to_owned(),
        Some(text) => format!("s{}", escape(text)),
    }
}

pub(crate) fn transcript_needle(session: &str) -> String {
    opt_text(Some(session))
}

pub(crate) fn encoded_transcript_matches(encoded: &str, needle: &str) -> bool {
    encoded.split('\t').nth(16) == Some(needle)
}

fn opt_text_field(field: &str) -> Option<Option<String>> {
    if field == "n" {
        return Some(None);
    }
    Some(Some(unescape(field.strip_prefix('s')?)?))
}

fn opt_num(value: Option<u64>) -> String {
    match value {
        None => "n".to_owned(),
        Some(number) => format!("s{number}"),
    }
}

fn opt_num_field(field: &str) -> Option<Option<u64>> {
    if field == "n" {
        return Some(None);
    }
    Some(Some(field.strip_prefix('s')?.parse().ok()?))
}

/// Lanes by id, with idle tracking and suspension.
#[derive(Debug, Default)]
pub struct Registry {
    lanes: BTreeMap<String, Arc<Lane>>,
    /// When each lane's record last could have changed: `insert` and `get_mut`, the only ways to
    /// write one, give it the next number. In memory only.
    stamps: BTreeMap<String, u64>,
    last_stamp: u64,
    /// Parent id to the ids of its lanes in `lanes`, sorted by `(lane_seq, id)`: admission order.
    /// `insert` and `remove` keep it. A parent that is gone or unknown keeps its children here.
    children: BTreeMap<String, Vec<String>>,
}

impl Registry {
    pub fn insert(&mut self, lane: Lane) {
        self.last_stamp += 1;
        self.stamps.insert(lane.id.clone(), self.last_stamp);
        self.unindex(&lane.id);
        if let Some(parent) = &lane.parent {
            match self.children.get_mut(parent) {
                Some(ids) => {
                    let key = (lane_seq(&lane.id), lane.id.as_str());
                    if let Err(at) = ids.binary_search_by(|id| (lane_seq(id), id.as_str()).cmp(&key)) {
                        ids.insert(at, lane.id.clone());
                    }
                }
                None => {
                    self.children.insert(parent.clone(), vec![lane.id.clone()]);
                }
            }
        }
        self.lanes.insert(lane.id.clone(), Arc::new(lane));
    }

    /// Drop the held lane `id` from its parent's children, and the parent's entry once empty.
    fn unindex(&mut self, id: &str) {
        let Some(parent) = self.lanes.get(id).and_then(|lane| lane.parent.as_deref()) else {
            return;
        };
        if let Some(ids) = self.children.get_mut(parent) {
            ids.retain(|child| child != id);
            if ids.is_empty() {
                self.children.remove(parent);
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&Lane> {
        self.lanes.get(id).map(|lane| lane.as_ref())
    }

    pub fn remove(&mut self, id: &str) -> Option<Lane> {
        self.stamps.remove(id);
        self.unindex(id);
        self.lanes.remove(id).map(|lane| Arc::try_unwrap(lane).unwrap_or_else(|shared| (*shared).clone()))
    }

    /// The lane to change in place. Its `parent` is fixed at `insert`, which indexes it.
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Lane> {
        let lane = self.lanes.get_mut(id).map(Arc::make_mut)?;
        if let Some(stamp) = self.stamps.get_mut(id) {
            self.last_stamp += 1;
            *stamp = self.last_stamp;
        }
        Some(lane)
    }
    /// The lane's stamp: unchanged means its record is unchanged.
    pub fn stamp(&self, id: &str) -> Option<u64> { self.stamps.get(id).copied() }
    pub fn ids(&self) -> impl Iterator<Item = &String> { self.lanes.keys() }
    pub fn shared(&self, id: &str) -> Option<Arc<Lane>> { self.lanes.get(id).cloned() }
    pub fn as_map(&self) -> &BTreeMap<String, Arc<Lane>> { &self.lanes }
}

mod report;

