//! The daemon's lane runtime. It admits lanes through [`Orch`], runs each one as a local task on
//! its own `Chat`, and answers the wire ops that spawn, list, follow, cancel and steer them.
//!
//! The daemon runs on one thread (its `LocalSet`), so every field is a `RefCell` and each borrow
//! stays inside one synchronous block. None is held across an await.
//!
//! This file is the module root: the vocabulary, re-exports and submodule declarations.
//! The behaviour sits beside it, one seam per file: `accessors`, `spawn`, `revival`, `turn`,
//! `events` and `control`, among the rest.

use chrono::{Local, NaiveDate};
use frank_archive::accounts;
use frank_runtime::runtime::{SteerCaps, expand_steer};
use frank_settings::daemon::DaemonSettings;
use frank_settings::gate::GateSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::metrics::MetricsSettings;
use frank_settings::msg::MsgSettings;
use frank_settings::providers::AccountsSettings;
use frank_settings::remote::{MachinesSettings, RemoteSettings};
use frank_settings::session::RetrySettings;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::frank_path;
use crate::orch::accounting::{Spend, TokenSplit};
use frank_lanes::children::{
    LaneProgress, LaneReport, LaneSpawn, LaneSpawnError, LaneSpawner, Revive, Reviver, RoleRoute,
    RunningLane, SpawnBudget, SpawnedLane, WidthCap, ended_without_yield_error, is_unfinished_end,
    yield_explanation,
};
use frank_runtime::generation::{Generation, InputStamp, broken_settings, input_stamp, keep_setup};
use crate::panel_reads::note_broken_settings;
use last_good::ReadSettings;
use frank_tools_lanes::msg::{self, AgentState, Hub};
use frank_runtime::runtime::setup::{Setup, print_warnings};
use frank_runtime::runtime::{Chat, hub_dir, open_hub};
use frank_session::session::{SessionEntry, SessionManager};
use frank_session::session::store_caps::TranscriptHold;
use frank_settings::Settings;
use frank_settings::repos::ReposSettings;
use frank_settings::task::{LandingScripts, TaskSettings, WaitMode};
use frank_settings::tools::ToolsSettings;
use frank_runtime::shared::Shared;
use frank_tools::bash::{ShellPolicy, ShellRefusal};
use frank_tools::jobs::{JobSummary, discard_journal, persist_services};
use frank_tools_lanes::tools::task::budget;
use frank_tools_lanes::tools::task::land;
use frank_rpc::commands::lane_services::ServiceRow;
use frank_rpc::commands::spawn_lane::SpawnLaneRequest;
use frank_rpc::daemon::SESSION_JOBS_DIR;
use frank_rpc::protocol::{ErrorCode, LaneRow, LaneTarget};
use frank_theme::chat_theme;
use frank_types::hook::PromptSource;
use frank_types::inflight::InflightMeter;
use frank_panel_wire::{IrcMessage, LaneStep as Step};
use frank_types::{
    AgentEvent, Call, JsonObject, LaneState, Message, QuotaWindow, ThinkingLevel, now_ms,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::refill::{self, DailyVerdict, LocalDay};
use super::{LaneSettle, agent_tree, git_peer, judge_flags, outage, revive};
use frank_settings::judge::JudgeSettings;
use events::{send_report, send_report_off_loop};

mod accessors;
mod accum;
mod balancer;
mod children;
mod control;
mod grants;
mod workspace;
mod counts;
mod experiment;
mod events;
mod git;
mod group_slots;
mod journal_owned;
pub mod lane_files;
mod last_good;
mod load; mod move_lane; mod park; mod placement_paths; mod playbook; mod remote;
mod report;
mod resume;
mod resume_handover;
mod revival;
mod rows;
mod spawn;
pub(crate) mod spend;
mod step;
mod provider_slot;
mod queued;
mod throttle;
mod turn;
use accum::Accum;
pub(super) use playbook::seat_default_playbook;
pub use counts::{Counts, Wait};

use children::{
    children_busy, descendants_in_live, effective_thinking, task_parent_accepts,
};
use git::{commit_leftovers_off_loop, sha_on_any_ref};
use load::{ProcTable, lane_loads, process_table_cached};
use throttle::{CpuRead, LaneCpu, ThrottleState};
use placement_paths::same_file;
use report::{flag_unbacked, flag_yield_data, read_settled, stopped_jobs_list, with_outcome};
use resume::WAKE;
use step::Stepping;

use crate::admission::{ParentCap, cpu_budget_refusal, lane_cap_refusal, pause_refusal};
use crate::lane_workspace::{
    AUTO_PLACED_SEATS, AllocError, LaneCapability, LaneWorkspace, LaneWorkspaceRequest,
    VaultPolicy, commit_vault_leftovers, lane_tip, sweep_retired,
};
use crate::notify;
use crate::orch::budget::Budget;
use crate::orch::resolve::Resolver;
use crate::orch::{CANCELLED_BY_PARENT, LaneLimits, LaneOutcome, Orch, Reserve, Written};
use crate::schedule::Schedules;
use remote::{PlacedLaunch, Placement, Plan, spawn_key};

/// Runs `work` on a thread of its own and gives back its value, or `None` when the thread could
/// not start or did not finish. The lanes poll's disk and process reads use this instead of the
/// blocking pool, as the sessions build reads do: lanes that start or end in a burst fill the pool,
/// and the poll must still answer.
pub(crate) async fn on_own_thread<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (filled, answer) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
        let _ = filled.send(work());
    });
    match spawned {
        Ok(_) => answer.await.ok(),
        Err(_) => None,
    }
}

/// The `task.width` cap a revived lane runs under: the spawn's own cap when it names one.
fn revive_width_cap(explicit: Option<WidthCap>, prior: Option<&WidthCap>) -> Option<WidthCap> {
    explicit.or_else(|| prior.cloned())
}

/// Why a spawn that names no machine stays on this machine instead of `auto_place`.
/// A spawn stays here only for a revive, a resume, a peer's pinned spawn, or a spawn that shares the
/// parent's checkout (`shares_checkout` below). A `context` travels on the wire and a board is not
/// sent, so neither keeps a spawn here. A width cap is not a reason either: every pool Frank unit carries one.
/// A child lane whose parent this daemon knows takes the parent's machine, unless its seat is `owner`,
/// `reviewer` or `verifier`; those go through `auto_place`.
/// The child and read-only reasons give way to the load ceiling: see `yields_to_load`.
/// The reason `skip_auto_place` gives for a child lane that takes its parent's machine.
const CHILD_TAKES_PARENT: &str = "a child lane takes its parent's machine";
const READ_ONLY_STAYS: &str = "a read-only lane stays here"; // unless over the load ceiling: `yields_to_load`

/// Whether this machine is at or over its load ceiling: the test `auto_place` applies to the same
/// one-minute load average and `remote.placeLoadFactor`. A factor of 0 leaves the load unchecked.
fn over_load_ceiling(factor: f64, load: Option<f64>, threads: usize) -> bool {
    factor > 0.0 && load.is_some_and(|load| load >= threads as f64 * factor)
}

/// Whether `reason`, which keeps a lane with its parent or on this machine, gives way so that
/// `auto_place` may move the lane: only the child and read-only reasons, only over the load ceiling and
/// with a peer to take it. A child of a lane on a peer follows its parent, and a lane that shares the
/// parent's checkout (a verifier does) stays.
fn yields_to_load(
    reason: Option<&str>,
    parent_on_peer: bool,
    shares_checkout: bool,
    has_peer: bool,
    over_ceiling: bool,
) -> bool {
    matches!(reason, Some(CHILD_TAKES_PARENT | READ_ONLY_STAYS))
        && !parent_on_peer
        && !shares_checkout
        && has_peer
        && over_ceiling
}

/// What git prints for `args` in `dir`, `None` when it fails. Blocks.
fn git_line(dir: &Path, args: &[&str]) -> Option<String> {
    std::process::Command::new("git")
        .arg("--literal-pathspecs")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Select a remote-safe start for load placement. `auto_place` checks the brief against exactly
/// this commit, including a pushed review head that differs from the placed base. Blocks on git.
fn peer_start(
    cwd: &Path,
    source_root: &Path,
    review_head: Option<&str>,
    write: bool,
    fetch_timeout: Duration,
) -> Option<String> {
    // The prefix is empty only at the top of a checkout.
    if git_line(cwd, &["rev-parse", "--show-prefix"]).as_deref() != Some("") {
        return None;
    }
    let review = review_head.filter(|head| !head.is_empty());
    let head = git_line(cwd, &["rev-parse", "--verify", "--quiet", "--end-of-options",
        &format!("{}^{{commit}}", review.unwrap_or("HEAD"))])?;
    let pushed = on_remote_ref(cwd, &head);
    if review.is_some() && !pushed {
        return None;
    }
    if !write && pushed {
        return Some(head);
    }
    let (repo, _) = crate::lane_workspace::repo_place(cwd)?;
    let base = crate::lane_workspace::resolve_placed_base(&repo, source_root, fetch_timeout).ok()?;
    if write {
        git_line(cwd, &["merge-base", "--is-ancestor", "HEAD", &base])?;
    }
    ((write && review.is_none()) || head == base).then_some(base)
}

/// Whether a remote-tracking ref of the repository at `cwd` contains `commit`. Blocks on git.
fn on_remote_ref(cwd: &Path, commit: &str) -> bool {
    git_line(cwd, &["for-each-ref", "--count=1", "--contains", commit, "refs/remotes"])
        .is_some_and(|refs| !refs.is_empty())
}

fn skip_auto_place(
    revive: bool,
    resume: bool,
    pinned: bool,
    shares_checkout: bool,
    parent_known: bool,
    seat: &str,
) -> Option<&'static str> {
    if revive {
        Some("a revive stays here")
    } else if resume {
        Some("a resume stays here")
    } else if pinned {
        Some("a spawn a peer sent stays where it was sent")
    } else if shares_checkout {
        Some("it shares the parent's checkout")
    } else if parent_known && !AUTO_PLACED_SEATS.contains(&seat) {
        Some(CHILD_TAKES_PARENT)
    } else {
        None
    }
}

/// What a held parent's poll does next. A paused daemon defers the wake: its children keep
/// running (a pause no longer cancels lanes), and their results wait for the resume that lifts the
/// pause (docs/usage.md "Pausing lane work").
#[derive(Debug, PartialEq, Eq)]
enum HoldStep {
    /// Children run, or results wait out a pause: poll again on a settle or the poll interval.
    Wait,
    /// Undelivered child results and no pause: wake the parent to read them.
    Wake,
    /// Nothing running and nothing to deliver: end the hold.
    End,
}

fn hold_step(running_children: usize, pending_completions: usize, paused: bool) -> HoldStep {
    match (running_children, pending_completions, paused) {
        (0, 0, _) => HoldStep::End,
        (0, _, true) => HoldStep::Wait,
        (0, _, false) => HoldStep::Wake,
        _ => HoldStep::Wait,
    }
}

/// The refusal a lane's shell answers with. A read-only lane refuses git that writes; a seat named in
/// `lanes.readOnlySeats` also refuses `cargo`, so it never takes a build slot. Every lane, write or
/// read-only, also refuses a mutating git verb aimed at the main worktree (see
/// [`crate::lane_workspace::shell_refuses_git_write_in_main_worktree`]), so a write lane cannot switch, merge,
/// commit or reset the root chat's checkout from inside its own shell. `own_worktree` is the lane's
/// own worktree (or, when it has none, the directory it runs in); `None` keeps the main-worktree
/// guard off, as for a lane with no resolvable workspace. Both live here, so a command refused by
/// any is refused. `scratch` is the lane's scratch folder (`FRANK_SCRATCH`): a read-only lane may run
/// `git init` and `git clone` inside it and nowhere else.
pub(super) fn shell_refuse(
    write: bool,
    seat: &str,
    read_only_seats: &[String],
    own_worktree: Option<PathBuf>,
    scratch: Option<PathBuf>,
) -> Option<ShellRefusal> {
    let read_only = read_only_seats.iter().any(|name| name == seat);
    (!write || read_only || own_worktree.is_some()).then(|| {
        let seat = seat.to_owned();
        Rc::new(move |command: &str, cwd: Option<&Path>| {
            if !write
                && let Some(refusal) = crate::lane_workspace::shell_refusal(
                    command,
                    cwd,
                    scratch.as_deref(),
                    own_worktree.as_deref(),
                )
            {
                return Some(refusal);
            }
            if let Some(own) = &own_worktree
                && let Some(refusal) =
                    crate::lane_workspace::shell_refuses_git_write_in_main_worktree(command, own)
            {
                return Some(refusal);
            }
            if read_only {
                return crate::lane_workspace::cargo_refusal(command, &seat);
            }
            None
        }) as ShellRefusal
    })
}

/// The caps a spawn carries in this daemon's own `Budget`: the same six axes, with the wall time
/// in seconds. The one place a spawn's caps become the per-lane budget that admission clamps and
/// the row stores.
fn lane_budget(caps: SpawnBudget) -> Budget {
    Budget {
        max_requests: caps.requests,
        max_input_tokens: caps.input_tokens,
        max_output_tokens: caps.output_tokens,
        // A task item that names `usdMicros: 0` means "no price cap" (the schema's minimum is 0 and
        // models spell "unset" as 0); Some(0) was enforced as a zero cap, so reviewer/verifier
        // children died at once with "The child spent its budget: cost ran out."
        max_usd_micros: caps.usd_micros.filter(|v| *v > 0),
        max_wall: caps.wall_secs.map(Duration::from_secs),
        max_account_usage: caps.account_usage,
    }
}

/// A lane row's caps back in the spawn's carrier, for the two axes the chat enforces itself.
/// `frank-coding` cannot name this crate's `Budget`, so they travel as the type both crates share.
/// The token and price axes are read off the row here, never by the chat.
fn lane_caps(budget: Budget) -> SpawnBudget {
    SpawnBudget {
        requests: budget.max_requests,
        wall_secs: budget.max_wall.map(|wall| wall.as_secs()),
        account_usage: budget.max_account_usage,
        ..SpawnBudget::default()
    }
}

/// The follow-up turn a yield seat that stopped clean without calling `yield` gets, re-sent while
/// it makes new tool calls (up to `lanes.yieldNudgeRearms` more) before its settle fails. The prose
/// reads as a finished report, so the nudge asks for a `yield` when the work is done and tells it to
/// carry on with its next step when it is not.
const YIELD_NUDGE: &str = "You stopped without calling yield. If your work is done, call yield with your result. If it is not, carry on with your next step.";

/// A reply of the run longer than this that opens with a status word is taken as the report itself,
/// so a later short text is not accepted as the report at the first stop: it may only point back.
const STUB_GUARD_CHARS: usize = 300;

/// The turn a lane gets after its cheap model failed the task and the seat's own model took over.
fn step_up_text(reason: &str, yield_offered: bool) -> String {
    let finish = if yield_offered {
        ", and finish with a yield"
    } else {
        ""
    };
    format!(
        "The last turn did not finish the task: {reason}. A stronger model has taken over this session. Check the work so far, carry on from where it stopped{finish}."
    )
}

/// The nudge a seat gets when it stops without yielding: `YIELD_NUDGE`, then its own last text
/// quoted back as context.
pub(crate) fn yield_nudge_text(last_text: &str) -> String {
    let last = last_text.trim();
    if last.is_empty() {
        return YIELD_NUDGE.to_owned();
    }
    format!("{}\n\nYour last message was:\n\n{}", YIELD_NUDGE, last)
}

/// A spawn pinned to a commit of the checkout it runs in, from a `Repo` target.
struct Pinned {
    base: String,
}

/// What a revive attempt came to: admitted as a new lane, never revivable (the lane is gone, no
/// longer failed, has no revive target, or its launch failed rather than a gate refusing it), or
/// refused for now by a gate, so it stays queued. `Held` is refused for this lane only (a client has
/// its session open, or its turn runs): it stays queued and the lanes behind it still run.
enum Revived {
    Admitted,
    Unrevivable,
    Refused,
    Held,
}

/// Why a spawn failed, with the wire code when the failure has one. `refused` is true when
/// admission turned the spawn away (a pause, a cap, a ceiling, a disk floor, an outage, a remote
/// resume) rather than the launch failing; a refused spawn is not a failed launch of its unit.
#[derive(Debug, PartialEq)]
pub struct SpawnFailure {
    pub code: Option<ErrorCode>,
    pub message: String,
    pub refused: bool,
}

impl From<String> for SpawnFailure {
    fn from(message: String) -> Self {
        Self {
            code: None,
            message,
            refused: false,
        }
    }
}

impl SpawnFailure {
    /// A reservation the orch core refuses for capacity (the daemon permit pool, or the tree's
    /// total cap) is an admission refusal: the spawn waits for a settle, so its lane stays queued.
    fn reserved(error: crate::orch::registry::SpawnError) -> Self {
        Self {
            code: None,
            refused: matches!(error, crate::orch::registry::SpawnError::AtCapacity { .. }),
            message: error.to_string(),
        }
    }

    fn allocation(error: &AllocError) -> Self {
        match error {
            AllocError::BaseMissing { .. } => Self {
                code: Some(ErrorCode::BaseMissing),
                message: error.to_string(),
                refused: false,
            },
            _ => Self {
                code: None,
                message: format!("allocating the lane workspace: {error:?}"),
                refused: false,
            },
        }
    }
}

/// A lane that is still running in this process.
struct Live {
    cancel: CancellationToken,
    /// `None` until the lane's chat is built.
    chat: Option<Rc<Chat>>,
    pending: Vec<String>,
    /// The directory and profile the lane's chat expands its steers with, so a steer sent before the
    /// chat exists is measured on the text the chat will queue. `None` for a lane that runs elsewhere.
    steer_host: Option<(PathBuf, Option<String>, Option<bool>)>,
    report: watch::Sender<Option<LaneReport>>,
    /// Set while the lane's last run ended with children still running, so its chat is held
    /// for them until the hold reaps it. The run that reuses the held chat clears it.
    held: bool,
    /// What the hold keeps for the wake run: the ended run's hub mail and worktree, so the
    /// wake continues with the lane's own hub identity and its children keep their cwd. The
    /// reaper drops the worktree when the hold ends without a wake.
    hold: Option<Hold>,
    /// `Some` while the lane swaps between its seat's model and a `task.stepDown` one.
    step: Option<Stepping>,
}

struct Hold {
    /// The identity this hold was minted with. The hold task that created it owns the entry's
    /// hold only while the entry still carries this id: a wake that takes the hold, a cancel,
    /// or a successor's own hold each end that ownership, whatever `held` and the chat say.
    id: u64,
    mail: Option<LaneMail>,
    workspace: Option<LaneWorkspace>,
    /// The hold of a cancelled or failed lane: a steer does not wake it.
    stopped: bool,
}

/// A lane waiting in the resume queue.
struct QueuedResume {
    label: Option<String>,
    /// The write lease on the lane's transcript, so no other process writes it before the lane's
    /// chat opens it. `None` when the row's file is missing or another process already holds it.
    hold: Option<TranscriptHold>,
}

/// What one lane task needs once it is admitted.
struct Job {
    lane: String,
    task: String,
    seat: String,
    /// The instant the spawner decided this lane should run; `None` when it was not queued.
    queued_at_ms: Option<i64>,
    /// The model the spawn named. `None` leaves the lane's chat to resolve it from the seat, the
    /// profile and the playbook as it builds, so a profile switched after the daemon started counts.
    model: Option<String>,
    /// The route a placed lane walks: the chain its placer resolved, from the lane's row.
    /// Empty for every other lane, whose chat resolves its route from its seat.
    chain: Vec<String>,
    /// The thinking level the spawn named. `None` leaves the lane's chat to resolve it from the seat
    /// and the settings.
    thinking: Option<ThinkingLevel>,
    /// The approval mode the spawn carries, from its row. `None` leaves the chat to resolve the
    /// mode from its own settings.
    approval_mode: Option<frank_types::ApprovalMode>,
    /// The owning chat's approval journal, from the lane's row. `None` leaves its tickets in its own folder.
    approval_target: Option<frank_lanes::children::ApprovalTarget>,
    cwd: PathBuf,
    transcripts: PathBuf,
    /// The daemon's lane folder (`LaneWorkspace::lane_dir()`), `None` when the lane has none.
    lane_folder: Option<PathBuf>,
    /// The session file the lane resumes, if it revives a child that already ran.
    resume: Option<PathBuf>,
    /// Whether the wait calls a restart cut in `resume` run again before the first model request. False for
    /// a run with new text, which must not sit behind a wait.
    rerun_waits: bool,
    workspace: Option<LaneWorkspace>,
    cancel: CancellationToken,
    shell: Rc<ShellPolicy>,
    mail: Option<LaneMail>,
    concurrency: Option<Arc<group_slots::GroupSlots>>,
    /// The lane's name in the metrics index, `<parent session id>#<child id>`, for a lane a `task`
    /// call spawned.
    lane_index: Option<String>,
    /// The parent session whose board the lane acts on. A lane no session called is its own board's
    /// parent, so its board is shared with the children it spawns.
    board_parent: String,
    /// The profile the spawning session pinned over `activeProfile`, so the lane builds under it.
    profile: Option<String>,
    /// The trust choice the spawn carried, under which the lane's settings load.
    trust: Option<bool>,
    /// The `context` its `task` call shared with every item, for the child's `§ Context` section.
    context: Option<String>,
    /// The spawning run's built-in tool names, `None` when that run named no tool flag.
    tools: Option<Vec<String>>,
    /// The journal the lane's background jobs are recorded in.
    jobs_journal: Option<PathBuf>,
    /// The delegation level of the parent that spawned this lane, `None` for a lane with no
    /// `task`-call parent. The chat caps the seat's own level at it.
    delegation: Option<frank_types::Delegation>,
    /// The caps the lane runs under, from its row: the spawn's own, clamped to what its ancestors
    /// have left. The chat tightens the seat's `requests` and `wall_secs` with them.
    budget: SpawnBudget,
    /// Answers the revive that launched this lane once its first run is known: `Ok` when its chat is
    /// built, `Err` when it settles failed before one is. `None` for a lane nothing waits on.
    ready: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
}

/// One lane's turn, as `converse` runs it: the job's parts, borrowed.
struct Converse<'a> {
    lane: &'a str,
    task: &'a str,
    thinking: Option<ThinkingLevel>,
    seat: &'a str,
    model: Option<&'a str>,
    /// The run's provider permit slot.
    provider_slot: Rc<provider_slot::ProviderSlot>,
    /// When the spawner decided this lane should run, stamped at the launch site. `None` for a
    /// lane spawned with no queue; the archive then records `queued_at_ms = started_ms`.
    queued_at_ms: Option<i64>,
    /// The chain the lane's row carries, empty when it walks its seat's rows.
    chain: &'a [String],
    cwd: &'a Path,
    transcripts: &'a Path,
    /// The daemon's lane folder, passed to the lane's chat.
    lane_folder: Option<PathBuf>,
    cancel: &'a CancellationToken,
    accum: &'a mut Accum,
    /// The job's `ready`, taken once the lane's first run is known.
    ready: &'a mut Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    /// The lane's chat once it is built. `run` takes it back to run the memory pass after the
    /// lane has settled.
    chat: &'a mut Option<Rc<Chat>>,
    /// The session's leaf before this run's first send, so the run's report is read from its own entries.
    leaf_before: &'a mut Option<String>,
    /// The text accepted as the report at the first stop, already checked, so settle does not check it again.
    first_stop: &'a mut Option<String>,
    /// The lane's start commit, `None` for a shared checkout: the `yield` tool's ROUTINE test reads it.
    start_head: Option<String>,
    shell: Rc<ShellPolicy>,
    lane_index: Option<&'a str>,
    mount: Option<msg::Mount>,
    /// The session file the lane resumes, when it revives a child that already ran.
    resume: Option<&'a Path>,
    /// The job's `rerun_waits`.
    rerun_waits: bool,
    /// The parent session whose board the lane acts on. A lane no session called is its own board's
    /// parent, so its board is shared with the children it spawns.
    board_parent: &'a String,
    /// The profile the spawning session pinned over `activeProfile`.
    profile: Option<&'a str>,
    /// The trust choice the spawn carried, under which the lane's settings load.
    trust: Option<bool>,
    /// The `context` its `task` call shared with every item of the batch.
    context: Option<&'a str>,
    /// The spawning run's built-in tool names, `None` when that run named no tool flag.
    tools: Option<Vec<String>>,
    /// The journal the lane's background jobs are recorded in.
    jobs_journal: Option<PathBuf>,
    /// The delegation level of the parent that spawned this lane, `None` for a lane with no
    /// `task`-call parent.
    delegation: Option<frank_types::Delegation>,
    /// The caps the lane runs under, from its row.
    budget: SpawnBudget,
    /// The approval mode the lane's row carries, handed to its chat.
    approval_mode: Option<frank_types::ApprovalMode>,
    /// The owning chat's approval journal the lane's row carries, handed to its chat.
    approval_target: Option<frank_lanes::children::ApprovalTarget>,
}

/// The hub a lane's tools act on, and what settling the lane does there.
struct LaneMail {
    hub: Arc<Hub>,
    /// The id the lane answers to on the hub: the one the spawning `task` call gave the child, or
    /// the lane's own id for a lane an operator spawned.
    agent: String,
    /// Who a finished lane's report goes to when no `task` call is waiting for it.
    owner: String,
    /// The `task` call that spawned the lane collects the result itself, so only an operator lane
    /// posts its report to its owner's inbox.
    post_report: bool, scheduled_reviewer: bool,
}

/// A lane's wait on its group's admission slots, listed by [`LaneRuntime::admission_waits`]
/// while it runs. The lane is listed only when the group has no free slot at the start; the drop
/// clears it however the wait ends, a permit or a cancel.
struct AdmissionWait<'a> {
    runtime: &'a LaneRuntime,
    lane: String,
}

impl<'a> AdmissionWait<'a> {
    fn begin(runtime: &'a LaneRuntime, lane: &str, has_room: bool) -> Self {
        if !has_room {
            runtime
                .admission_waits
                .borrow_mut()
                .insert(lane.to_owned(), now_ms());
        }
        Self {
            runtime,
            lane: lane.to_owned(),
        }
    }
}

impl Drop for AdmissionWait<'_> {
    fn drop(&mut self) {
        self.runtime.admission_waits.borrow_mut().remove(&self.lane);
    }
}

/// One config generation per (cwd, profile, trust), shared by this daemon's lanes, with the input stamp it
/// was built from. The trust is part of the key, so a trusted and an untrusted load of one folder never share a host.
type HostKey = (PathBuf, Option<String>, Option<bool>);
type HostGenerations = HashMap<HostKey, (InputStamp, Arc<Shared>, std::time::Instant)>;

/// `loaded`, or `last`'s settings moved to `cwd` when the load failed because a settings file does not
/// load; that file is logged once per change. With no `last`, and for any other failure, the error
/// stands.
fn or_last(loaded: anyhow::Result<Setup>, cwd: &Path, last: Option<&Setup>) -> anyhow::Result<Setup> {
    let error = match loaded {
        Ok(setup) => return Ok(setup),
        Err(error) => error,
    };
    let Some(last) = last else {
        return Err(error);
    };
    let project = cwd.join(&last.app.project_config_dir).join(frank_settings::FILE);
    let Some(broken) = broken_settings(&last.global_file, &project) else {
        return Err(error);
    };
    note_broken_settings(&broken);
    Ok(keep_setup(cwd, last))
}

/// One host key's generation, its input stamp, and the settings its files gave when they loaded.
type HostLoad = (InputStamp, Arc<Shared>, Option<Arc<Setup>>);

/// Reads one host key's generation from its files. `load_stamped` takes the stamp and reads the setup
/// again while a settings file moves under it. An edit of another input after the stamp reads as newer
/// than it and the next spawn rebuilds.
fn load_host(key: &HostKey, last: Option<&Setup>) -> anyhow::Result<HostLoad> {
    let mut read = None;
    let (setup, stamp) = frank_runtime::generation::load_stamped(|| {
        let loaded = Setup::load_in(key.0.clone(), key.2);
        // Copied before the profile is laid over it: see `ReadSettings`.
        read = loaded.as_ref().ok().map(|setup| Arc::new(keep_setup(&key.0, setup)));
        let mut setup = or_last(loaded, &key.0, last)?;
        setup.override_profile(key.1.clone())?;
        Ok(setup)
    })?;
    let shared = Arc::new(Shared::load(Arc::new(setup))?);
    print_warnings(&shared.generation().seats.diagnostics);
    Ok((stamp, shared, read))
}

/// The load of one host key a lane is running on a blocking thread. It leaves `host_loads` when it
/// ends, however it ends, so the lanes waiting on it load the key themselves rather than wait forever.
struct PendingHostLoad<'a> {
    loads: &'a RefCell<HashMap<HostKey, Rc<tokio::sync::Notify>>>,
    key: HostKey,
    done: Rc<tokio::sync::Notify>,
}

impl Drop for PendingHostLoad<'_> {
    fn drop(&mut self) {
        self.loads.borrow_mut().remove(&self.key);
        self.done.notify_waiters();
    }
}

pub struct LaneRuntime {
    orch: Rc<RefCell<Orch>>,
    live: RefCell<BTreeMap<String, Live>>,
    counts: RefCell<BTreeMap<String, Counts>>,
    /// The largest CPU seconds and resident MiB each lane's processes showed in a `rows` sample.
    peaks: RefCell<BTreeMap<String, frank_rpc::protocol::LaneProcs>>,
    /// The settled lanes the panel document last carried, so `panel_lanes` does not rebuild them.
    panel_cache: RefCell<BTreeMap<String, rows::PanelLane>>,
    workspace_root: PathBuf,
    settings: Settings,
    /// The caps a steer sent before a lane's chat exists is held to, read from `settings` at start.
    steer_caps: SteerCaps,
    /// The generation the daemon loaded its config from. The refill pool reads its seats and its
    /// model resolution from here.
    generation: Arc<Generation>,
    /// The live generation the daemon last read, with the input stamp it was read at. Both advance
    /// together on a reload, so a check that finds no moved input reads the retained generation.
    generation_cache: std::sync::Mutex<(Arc<Generation>, InputStamp)>,
    agent_dir: PathBuf,
    /// One hub per project directory, opened by the first lane that needs it.
    hubs: RefCell<BTreeMap<PathBuf, Arc<Hub>>>,
    /// Lanes a `task` call spawned, with the id that call gave each. `collected_calls` names the
    /// model calls those lanes journaled with it.
    task_born: RefCell<BTreeMap<String, String>>,
    task_limits: RefCell<BTreeMap<String, Weak<group_slots::GroupSlots>>>,
    /// One semaphore per provider with a `providers.<name>.maxConcurrentLanes` cap, created by the
    /// first lane that runs on it.
    provider_limits: RefCell<BTreeMap<String, Arc<tokio::sync::Semaphore>>>,
    /// Woken when a lane is moved to another model, so one queued for its old provider's permit stops waiting.
    lane_moved: tokio::sync::Notify,
    /// The lanes waiting on their group's admission slots, each with the epoch milliseconds its
    /// wait began. A lane is here only while its wait runs.
    admission_waits: RefCell<BTreeMap<String, u64>>,
    /// The places a restart took in the `task` groups for the lanes it restores, by lane id, until
    /// each lane's run takes it.
    restored_places: RefCell<BTreeMap<String, queued::Place>>,
    /// The lanes a restart launched whose first run has not returned. They count against
    /// `daemon.restartResumeMax` together with the crash start and `revive --batch`.
    first_resumed_turns: RefCell<BTreeSet<String>>,
    /// The lanes a restart queued for resume that have not launched yet, by lane id. The pacer
    /// takes each out as it launches it, and a cancel takes it out at once; `reconcile_stranded`
    /// counts them live until then.
    resume_queue: RefCell<BTreeMap<String, QueuedResume>>,
    /// When the daemon that handed over was running, read before its handover list is taken. `None`
    /// when it died without one. It bounds the duration of a tool call left without a result.
    pub(crate) previous_ran: Option<std::ops::RangeInclusive<u64>>,
    /// When this daemon started, which its handover list carries to the next one.
    started_ms: u64,
    /// The transcript holds of launched resumes whose chat is not built yet, by lane id.
    launch_holds: RefCell<BTreeMap<String, TranscriptHold>>,
    /// This daemon's directory, where the forwards to peer machines keep their local sockets.
    daemon_dir: PathBuf,
    /// This daemon's socket, which every lane tool process carries in `FRANK_LANE_DAEMON_SOCKET`.
    daemon_socket: PathBuf,
    /// The folder of each lane's job journal, `<lane>.json`.
    jobs_dir: PathBuf,
    /// The worktree of each running write lane, where its branch head is read.
    worktrees: RefCell<BTreeMap<String, PathBuf>>,
    /// True once a drain began: from then on a spawn is refused, so the lane count a drain waits
    /// on can only fall.
    stopping: Cell<bool>,
    /// Wakes the resume pacer when `clear_stop` lifts the stop.
    stop_cleared: tokio::sync::Notify,
    /// True while one refill re-arm timer is pending, so a burst of settles that cannot launch
    /// arms one retry, not one per settle.
    refill_armed: Cell<bool>,
    /// True while one seat-list refresh runs on a blocking thread, so a tick during it starts no second one.
    seat_refresh_busy: Cell<bool>,
    /// Where the top-up pass stands: one pass runs at a time, and a trigger during it reruns it.
    refill_pass: Cell<super::refill::Pass>,
    /// The local day a refill spend cap paused the pool on. Set when the pause starts, so the
    /// settles that follow the same day neither re-read the spend nor log the pause again.
    refill_pause_day: Cell<Option<NaiveDate>>,
    /// The recurring lane schedules, saved in `<daemon dir>/schedules.json`.
    schedules: Schedules,
    /// The refill pool's last verdict on a launch: `Ok` when the machine had room, `Err` with the
    /// reason it held. `None` until a top-up has decided one.
    refill_verdict: RefCell<Option<Result<(), String>>>,
    /// Whether `lanes.refill` is on, re-read from the settings files at the start of each top-up pass.
    refill_switch: super::refill_switch::RefillSwitch,
    /// The (local day, `lanes.dailyMaxUsd` or `lanes.dailyMaxTokens`) pairs whose warn notice was
    /// logged. Entries from earlier days are dropped when a new one is added.
    daily_warned: RefCell<BTreeSet<(NaiveDate, &'static str)>>,
    /// The pending units whose brief file did not resolve and were named in the daemon log as
    /// skipped this daemon run, so `ready_units` names each one once rather than on every tick.
    brief_skipped: RefCell<BTreeSet<String>>,
    /// The day's spend, measured off the daemon thread. Admission reads it, a refresh fills it.
    daily_spend: super::refill::SpendCache,
    /// Each subscription account's highest window `used_percent` from the last poll that read it.
    /// A lane's `accountUsage` cap is the rise of the highest window since that lane's baseline,
    /// not this absolute percent.
    usage: RefCell<BTreeMap<String, f64>>,
    /// Each polled window, keyed `account\u{1}window`, replaced on every successful poll so an
    /// account the poll skipped does not keep a stale percent. Keeps the reset time too, so the
    /// open-ask scheduler can rest while an account is used up and go on at its reset.
    windows: RefCell<BTreeMap<String, QuotaWindow>>,
    /// Per-window percent when the lane's baseline was taken. A window that drops is re-pinned:
    /// that is a reset, not spend, and the climb after it counts.
    usage_base: RefCell<BTreeMap<String, BTreeMap<String, f64>>>,
    /// The providers that are down (out of credit, at capacity, or unreachable), the lanes each one paused and
    /// the lanes that wait in place for a probe to answer. Shared with each lane's chat as its `OutageWait`.
    outage: Rc<outage::Outages>,
    /// Whether the last admission check found the disk under the floor, so a refused admission
    /// notifies once on the edge rather than once per refusal.
    disk_short: Cell<bool>,
    /// One config generation per (cwd, profile, trust) across this daemon's lanes (`host_shared`).
    hosts: RefCell<HostGenerations>,
    /// When the dead host-key sweep last ran (`cached_host_off_thread`): a lane worktree's key is dropped
    /// when its directory is gone, and sweeping once per reload poll instead of on every lookup keeps a
    /// burst of 1,000 lanes from stating every key of every lane on each lookup.
    host_sweep_at: Cell<std::time::Instant>,
    /// The settings last read per directory, for a start while a settings file does not load.
    read_settings: ReadSettings,
    /// The host keys a lane is loading now, with the notify its waiters sleep on (`host_shared_off_thread`).
    host_loads: RefCell<HashMap<HostKey, Rc<tokio::sync::Notify>>>,
    /// The daemon's ssh polls, read by `auto_place`, the balancer and the Devices tab.
    pub(crate) ssh_polls: crate::ssh_polls::SshPolls,
    /// The last roster poll of each `[machines]` row, read by the panel's peer lanes.
    peer_rosters: remote::PeerPolls<remote::PeerRoster>,
    /// The machines that refused or did not answer a placed spawn, which the placement walk skips.
    refusals: RefCell<remote::Refusals>,
    /// The spawns still being placed on each machine, counted against its `[machines].slots`.
    placing: remote::Placing,
    /// The short reports held to go out together: one batch per owner and hub for each second.
    short_batches: RefCell<Vec<ShortBatch>>,
    /// The spawns `spawn_detached` admitted on a local task that have not finished. A lane's live entry comes
    /// only once admission places it, so `follow` and `wait_settled` wait here first.
    admitting: RefCell<BTreeMap<String, watch::Sender<bool>>>,
    /// The reserved spawns of the auto-placed lanes their machine cannot hold yet, kept so that one it
    /// does not take runs here (`remote/run_here.rs`).
    run_here: RefCell<BTreeMap<String, Admission>>,
    /// The reservations whose lane-store write no admission has read yet; each closes when one has (`track_reservation`).
    reserving: RefCell<BTreeMap<String, watch::Receiver<()>>>,
    /// The id the next short batch takes, so a flush timer flushes only the batch it started.
    short_batch_seq: Cell<u64>,
    /// The id the next hold takes, so a hold task can tell its own hold in a lane's live entry
    /// from a successor's.
    next_hold: Cell<u64>,
    /// The last process-table read and when it was taken. The CPU reads share it through
    /// [`process_table_cached`].
    process_table: ProcTable,
    /// The last completed CPU reading, which admission checks; one `lanes.cpuSampleSecs` stale at most.
    cpu_sample: Cell<Option<(f32, f32)>>,
    /// Per-lane CPU throttle state the sampler keeps between samples (`lanes.laneCpuCapPercent`).
    throttle: RefCell<ThrottleState>,
    /// A keyed spawn whose preflight has not reserved yet. A repeat under the same key waits on the
    /// sender instead of reserving a second lane while `place` is off the daemon thread.
    key_claims: RefCell<BTreeMap<String, tokio::sync::watch::Sender<Option<String>>>>,
    /// The daemon's sessions, which a revive asks to give up the file it resumes. Set once the registry opens.
    sessions: std::cell::OnceCell<std::rc::Weak<crate::registry::Registry>>,
    /// The header id of each transcript path read so far, for `lane_holding_id`. A transcript's
    /// header id is written with the file and kept by every later rewrite, so an entry stays true. It
    /// is keyed by path because a lane's transcript can be reassigned or borrowed from a predecessor.
    session_ids: RefCell<HashMap<PathBuf, String>>,
}

/// Short reports that settle in the same unix second for one owner on one hub, held until that
/// second ends.
struct ShortBatch {
    id: u64,
    second: u64,
    hub: Arc<Hub>,
    owner: String, scheduled_reviewer: bool,
    entries: Vec<ShortEntry>,
}

/// One held report: its lane, the agent it answers as, its text, and whether its settle still has to
/// close that agent (a settle that held children keeps it open).
struct ShortEntry {
    lane: String,
    agent: String,
    text: String,
    close: bool,
}

/// Who holds a spawn key while its preflight runs.
enum HeldKey {
    /// This call reserved the key and must [`LaneRuntime::finish_key`].
    Owner,
    /// A lane already carries the key.
    Lane(String),
}

/// A spawn after its synchronous half: the lane it replays, or the lane reserved for it.
enum Reserved {
    Existing(String),
    New(Box<Admission>),
}

/// What `place_and_start` needs of a reserved spawn. The request is checked, its cwd is resolved and its
/// task is still raw: a remote lane's peer renders the brief.
struct Admission {
    lane: String,
    request: LaneSpawn,
    budget: Budget,
    pin: Option<Pinned>,
    replay_key: Option<String>,
    named: Option<String>,
    not_auto: Option<&'static str>,
    /// The machine a child lane's parent runs on, when that is a peer. Set only with `not_auto`.
    parent_machine: Option<String>,
    /// `not_auto` gives way to the load ceiling unless the lane needs this machine (`peer_start`).
    for_load: bool,
    worktree_from: Option<String>,
    seat: String,
    cwd: PathBuf,
    local_checked: bool,
    disk_floor_exempt: bool,
    /// The reservation's lane-store write, which the admission waits on before it places the lane.
    written: Written,
    /// The `placed` text of a lane whose machine did not take it: it starts here with no placement.
    fell_back: Option<String>,
    /// Why the lane waits for room, as reserved; taken when the admission is detached.
    waits: Option<String>,
    /// A new job, which waits for room instead of being refused for a passing shortage.
    may_wait: bool,
}

/// The message a failed spawn carries in its lane row and its error: the code's word, then the text.
/// Clears a lane's `admitting` entry and wakes its waiters when an admission ends, however it ends.
struct Admitting {
    runtime: Rc<LaneRuntime>,
    lane: String,
}

impl Drop for Admitting {
    fn drop(&mut self) {
        if let Some(done) = self.runtime.admitting.borrow_mut().remove(&self.lane) {
            done.send_replace(true);
        }
    }
}

fn coded_message(failure: &SpawnFailure) -> String {
    match failure.code.as_ref() {
        Some(code) => format!("{}: {}", code.word(), failure.message),
        None => failure.message.clone(),
    }
}

/// The spawner a lane's chat, and a root chat with lanes enabled, use to reach the runtime. It is
/// a cheap handle onto the one runtime.
pub struct DaemonLanes(pub Rc<LaneRuntime>);

impl LaneSpawner for DaemonLanes {
    fn spawn(&self, request: LaneSpawn) -> Result<SpawnedLane, LaneSpawnError> {
        let budget = lane_budget(request.budget);
        self.0
            .spawn_detached(request, budget)
            .map_err(|failure| LaneSpawnError::Failed(coded_message(&failure)))
    }

    fn write_mark(&self) -> u64 {
        self.0.orch.borrow().write_mark()
    }

    fn persisted(&self, mark: u64, lanes: &[String]) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        Box::pin(self.0.persisted(mark, lanes))
    }

    fn follow<'a>(
        &'a self,
        lane: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<LaneReport, String>> + 'a>> {
        Box::pin(self.0.follow(lane))
    }

    fn progress(&self, lane: &str) -> Option<LaneProgress> {
        self.0.progress(lane)
    }

    fn progress_all(&self, lanes: &[&str]) -> Vec<Option<LaneProgress>> {
        self.0.progress_all(lanes)
    }

    fn running_lanes(&self) -> Vec<RunningLane> {
        self.0.running_lanes()
    }

    /// Every lane the roster still has running, as `(lane id, label)`, with no `review_head` filter.
    fn running_lane_labels(&self) -> Vec<(String, String)> {
        self.0
            .orch
            .borrow()
            .roster()
            .into_iter()
            .filter(|lane| lane.state == LaneState::Running)
            .map(|lane| (lane.id.clone(), lane.label.clone().unwrap_or_default()))
            .collect()
    }

    /// Whether `lane` mirrors a lane another machine runs: its row carries the remote mirror.
    fn placed_remotely(&self, lane: &str) -> bool {
        self.0
            .orch
            .borrow()
            .lane(lane)
            .is_some_and(|row| row.remote.is_some())
    }

    fn cancel(&self, lane: &str, session: Option<&str>) -> Result<(), String> {
        self.0.cancel(lane, CANCELLED_BY_PARENT, session)
    }

    fn send(&self, lane: &str, text: &str) -> Result<(), String> {
        self.0.send(lane, text)
    }

    fn amend(&self, lane: &str, heading: &str, text: &str) -> Result<String, String> {
        self.0.amend(lane, heading, text)
    }

    fn board(&self) -> Option<Rc<dyn frank_lanes::board::BoardLink>> {
        Some(frank_lanes::board::local())
    }

    fn provider_down(&self, provider: &str) -> bool {
        self.0.outage.is_down(provider)
    }
}

/// Sends a held batch from its entries' own agents, then closes the agents whose settles held them
/// open. One entry goes out as its own text; two or more go as one mail from the first entry's agent,
/// a count line and then each lane's id and the first line of its report. Returns whether the mail
/// reached an inbox.
fn send_batch(batch: ShortBatch, recipient: String) -> bool {
    let Some(first) = batch.entries.first() else {
        return false;
    };
    let text = match batch.entries.as_slice() {
        [entry] => entry.text.clone(),
        entries => {
            let lines: Vec<String> = entries
                .iter()
                .map(|entry| {
                    format!(
                        "{}: {}",
                        entry.lane,
                        entry.text.lines().next().unwrap_or("")
                    )
                })
                .collect();
            format!(
                "{} lanes settled in the same second:\n{}",
                entries.len(),
                lines.join("\n")
            )
        }
    };
    let sent = send_report(&batch.hub, &first.agent, &recipient, &text, &first.lane);
    let closing: Vec<&str> = batch
        .entries
        .iter()
        .filter(|entry| entry.close)
        .map(|entry| entry.agent.as_str())
        .collect();
    if !closing.is_empty() {
        batch.hub.close_agents(&closing);
    }
    sent
}

/// The spawner a lane's own chat uses. A `task` child the lane spawns is parented to that lane, so
/// the tree, the depth and the cancel cascade see it under its spawner.
struct LaneChildren {
    runtime: Rc<LaneRuntime>,
    lane: String,
}

impl LaneSpawner for LaneChildren {
    fn spawn(&self, mut request: LaneSpawn) -> Result<SpawnedLane, LaneSpawnError> {
        request.parent.get_or_insert_with(|| self.lane.clone());
        let budget = lane_budget(request.budget);
        self.runtime
            .spawn_detached(request, budget)
            .map_err(|failure| LaneSpawnError::Failed(coded_message(&failure)))
    }

    fn write_mark(&self) -> u64 {
        self.runtime.orch.borrow().write_mark()
    }

    fn persisted(&self, mark: u64, lanes: &[String]) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        Box::pin(self.runtime.persisted(mark, lanes))
    }

    fn follow<'a>(
        &'a self,
        lane: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<LaneReport, String>> + 'a>> {
        Box::pin(self.runtime.follow(lane))
    }

    fn progress(&self, lane: &str) -> Option<LaneProgress> {
        self.runtime.progress(lane)
    }

    fn progress_all(&self, lanes: &[&str]) -> Vec<Option<LaneProgress>> {
        self.runtime.progress_all(lanes)
    }

    fn running_lanes(&self) -> Vec<RunningLane> {
        self.runtime.running_lanes()
    }

    fn free_width(&self) -> Option<(usize, usize)> {
        self.runtime.free_width(&self.lane)
    }

    fn role_route(&self, seat: &str) -> Option<RoleRoute> {
        self.runtime.orch.borrow().lane(&self.lane)?.role_routes.get(seat).cloned()
    }

    fn cancel(&self, lane: &str, session: Option<&str>) -> Result<(), String> {
        self.runtime.cancel(lane, CANCELLED_BY_PARENT, session)
    }

    fn send(&self, lane: &str, text: &str) -> Result<(), String> {
        self.runtime.send_from(Some(&self.lane), lane, text)
    }

    fn amend(&self, lane: &str, heading: &str, text: &str) -> Result<String, String> {
        self.runtime.amend(lane, heading, text)
    }

    fn board(&self) -> Option<Rc<dyn frank_lanes::board::BoardLink>> {
        Some(frank_lanes::board::local())
    }

    fn provider_down(&self, provider: &str) -> bool {
        self.runtime.outage.is_down(provider)
    }
}

/// The playbook a brief names, `.md` stripped: the lane row's `playbook`.
fn playbook_name(task: &str) -> Option<String> {
    frank_loader::workflow_check::playbook_named(task)
        .map(|name| name.strip_suffix(".md").unwrap_or(name).to_owned())
        .filter(|name| !name.is_empty())
}

