//! The one release path for a lane the daemon runs. [`LaneSettle`] marks the lane's row
//! terminal, frees its permit, and drops its workspace, exactly once on every path.
//!
//! Settling consumes the guard, so one guard cannot settle twice. A guard dropped without a
//! settle (a panic, an early return, a task cancelled at an await) settles the lane as failed.
//! A row that is already terminal is never settled again, so a stale second path changes
//! nothing.

use std::cell::RefCell;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

use frank_archive::claim_check::{GateLedger, GateOutcome, RefuseReason};
use frank_archive::index::Location;
use frank_archive::session_archive::job_labels::{LabelInputs, label_ended_job};
use frank_archive::session_archive::lane_facts::{
    self, GateStatus, LaneFacts, LandStatus, QueuedWrite, SettleReason,
};
use frank_fs::ordered_writer::OrderedWriter;
use frank_lanes::children::{ENDED_WITHOUT_YIELD, ENDED_WITHOUT_YIELD_REPORT_KEPT, without_length_cut};
use frank_proc::process_groups::{Pgid, kill_group, term_group};
use frank_archive::session_archive;
use frank_settings::Settings;
use frank_settings::lanes::LanesSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::task::TaskSettings;
use frank_tools_lanes::tools::task::land::{self, Landing, ReviewRule};

use crate::heap_release;
use crate::lane_workspace::{LaneWorkspace, retire_tmp_lane_dirs, retire_verify_scratch};
use crate::orch::registry::{Lane, LaneState};
use crate::orch::{LaneOutcome, Orch};
use crate::refill_feed::read_pipe;

/// Retires the ended lane's verifier scratch under `scratch_root` (`gate.scratchRoot`), whether or
/// not it has a workspace. Every drop of a settled lane's workspace retires its lane dir whole;
/// unsaved work is saved to a verified bundle and a live process or `lanes.keepLaneIds` keeps the dir.
/// A lane another lane has continued (a revive runs in the same dir) keeps its folder for that lane.
/// A held lane's children and wake still use its scratch; its release comes back through here.
pub fn keep_if_revivable(
    orch: &Orch,
    lane: &str,
    _workspace: Option<&mut LaneWorkspace>,
    scratch_root: &str,
) {
    let ended = orch.lane(lane).is_some_and(|row| {
        matches!(
            row.state,
            LaneState::Completed | LaneState::Failed | LaneState::Cancelled | LaneState::Budget
        )
    }) && !orch.has_successor(lane);
    if ended && orch.worktree_due(lane, std::time::SystemTime::now()) {
        let project = orch.lane(lane).and_then(|row| row.project.clone());
        retire_verify_scratch(scratch_root, lane, project.as_deref());
        retire_tmp_lane_dirs(lane, project.as_deref());
    }
}

/// Releases every board claim `lane` holds: the lane settled and can no longer continue in place.
pub fn release_claims(lane: &str) {
    if let Err(message) = frank_lanes::board::shared().release_lane(lane) {
        eprintln!("frank-daemon: lane {lane} board release: {message}");
    }
}

/// Stops the lane's processes and writes one daemon-log line per stop. Blocks while it polls.
/// Reap must scan again if any process stopped or a listing omitted the sweeping process.
pub(crate) fn stop_lane_logged(scope: &str, lane: &str, grace: Duration) -> bool {
    use std::io::Write as _;
    let (stopped, table_complete) = frank_proc::process_groups::stop_lane_processes(scope, lane, grace);
    let mut err = std::io::stderr().lock();
    for s in &stopped {
        let _ = writeln!(err, "{}", s.log_line(lane));
    }
    !stopped.is_empty() || !table_complete
}

/// Stops the lane's processes on their own thread: the stop polls with a blocking sleep, and this
/// runs on the daemon's executor.
pub(crate) fn spawn_stop_lane(scope: String, lane: String, grace: Duration) {
    std::thread::spawn(move || {
        stop_lane_logged(&scope, &lane, grace);
    });
}

/// Releases a settled lane's test kit holds and, when requested, first stops its remaining kit processes.
/// Both run on one thread: the stop polls with a blocking sleep, and the hold release reads the scratch tree.
fn reap_lane_kits(scope: &str, lane: &str, grace: Duration, stop: bool) {
    let (scope, owner) = (scope.to_owned(), lane.to_owned());
    let spawned = std::thread::Builder::new()
        .name("frank-kit-reap".to_owned())
        .spawn(move || {
            if stop {
                stop_lane_logged(&scope, &owner, grace);
            }
            frank_tools_lanes::tools::task::verifier_build::release_lane_kit_holds(&owner);
        });
    if let Err(error) = spawned {
        eprintln!("frank-daemon: lane {lane} kit reap: {error}");
    }
}

/// The persisted settle cause of a lane's turn, from its typed outcome. `Cancelled` and `Budget` are
/// outcome variants; `Failed` names a restart kill, the reply cap, or a stop without a yield (either
/// marker) in the daemon's own words. Every other outcome records no cause.
pub fn settle_reason(outcome: &LaneOutcome) -> Option<SettleReason> {
    match outcome {
        LaneOutcome::Cancelled(_) => Some(SettleReason::Cancelled),
        LaneOutcome::Budget(_) => Some(SettleReason::Budget),
        LaneOutcome::Completed => None,
        LaneOutcome::Failed(message) => {
            if message.starts_with(frank_rpc::protocol::RESTART_STOP)
                || message.starts_with(frank_rpc::protocol::NOT_RESUMED)
            {
                Some(SettleReason::RestartKilled)
            } else if message.contains(frank_agent::agent_loop::CONSECUTIVE_BAD_REPLIES) {
                Some(SettleReason::BadReplies)
            } else if without_length_cut(message).trim() == ENDED_WITHOUT_YIELD
                || without_length_cut(message).trim() == ENDED_WITHOUT_YIELD_REPORT_KEPT
            {
                Some(SettleReason::EndedWithoutYield)
            } else {
                None
            }
        }
    }
}

/// The gate verdict a top-level lane's settle checked: the landed sha, and the gate status it
/// recorded (`None` when the gate check failed for a reason with no status).
pub type GatedSha = (String, Option<GateStatus>);

/// Runs the gate-ledger check for `sha` in `cwd` off the blocking pool. The first value is whether `cwd`
/// holds the sha: `check_gate_run` returns `Ok` without reading the ledger when it does not, so only a
/// held sha has a verdict the gate ran for. The verdict is `GateOutcome::Passed` when the head carries
/// its gate proof and `GateOutcome::CarGated` when the `task.carGated` skip let an ungated head through:
/// no gate ran on this head.
pub async fn gate_check(cwd: PathBuf, sha: String, gate: GateLedger) -> (bool, Result<GateOutcome, RefuseReason>) {
    tokio::task::spawn_blocking(move || {
        let held = frank_archive::claim_check::repo_holds(&cwd, &sha);
        (held, frank_archive::claim_check::check_gate_run(&cwd, &sha, &gate))
    })
    .await
    .unwrap_or((false, Err(RefuseReason::GitUnavailable)))
}

/// The gate a settle records for a landing claim on `sha`: the sha and its status when `cwd` holds the sha,
/// `None` when it does not, since then no gate ran on that sha here.
pub fn gated_sha(held: bool, gate_ran: bool, sha: &str, verdict: &Result<GateOutcome, RefuseReason>) -> Option<GatedSha> {
    held.then(|| (sha.to_owned(), gate_status(gate_ran, verdict)))
}

/// The land status of a settle: the landing's own status, or `NotAttempted` when the land path never ran.
/// `PushedElsewhere` is not written: the land path returns no landing for a sha this repo does not hold
/// (`land::land_env`), so that case records `NotAttempted` too until a follow-up records it.
pub fn land_status(landing: Option<&Landing>) -> LandStatus {
    match landing {
        Some(Landing::Landed { .. }) => LandStatus::Landed,
        Some(Landing::Refused { status, .. }) => *status,
        None => LandStatus::NotAttempted,
    }
}

/// The gate status of a gate check. `gate_ran` is false when the lane has no gate lander or no
/// lander file, and `GateOutcome::CarGated` is the `task.carGated` skip that let an ungated head through:
/// in both cases no gate ran, so the status is `Absent`, not `Green`. Only `GateOutcome::Passed` with a
/// gate run records `Green`.
pub fn gate_status(gate_ran: bool, verdict: &Result<GateOutcome, RefuseReason>) -> Option<GateStatus> {
    match verdict {
        Ok(GateOutcome::Passed) if gate_ran => Some(GateStatus::Green),
        Ok(_) | Err(RefuseReason::NoGateRun(_)) => Some(GateStatus::Absent),
        Err(_) => None,
    }
}

/// The reviewer `(passes, fails)` on the landed head `sha`, counted off the blocking pool.
pub async fn review_counts(
    transcript: Option<PathBuf>,
    cwd: PathBuf,
    sha: String,
    review: ReviewRule,
    trunk: String,
) -> Option<(i64, i64)> {
    tokio::task::spawn_blocking(move || {
        land::review_counts(transcript.as_deref(), &cwd, &sha, &review, &trunk)
    })
    .await
    .ok()
}

/// The stdout of `git -C cwd <args>`, or `None` when git fails or exits non-zero.
fn git_stdout(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git").arg("-C").arg(cwd).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// What a settle reads off the lane's turn: the gate verdict, the reviewer counts, and the worktree state
/// read before the leftover commit.
pub struct SettleFacts {
    pub settle_reason: Option<SettleReason>,
    pub gated: Option<GatedSha>,
    pub review: Option<(i64, i64)>,
    pub land_status: LandStatus,
    pub worktree_dirty: Option<bool>,
    /// Whether the lane has a worktree of its own. The worktree and commit facts describe the lane only then:
    /// a lane in the shared checkout would otherwise record that checkout's state.
    pub own_worktree: bool,
}

/// Whether `git status` lists a change in `cwd`, read off the blocking pool. `None` when git fails, or when
/// the lane has no worktree of its own (`own_worktree` false).
pub async fn worktree_dirty(cwd: PathBuf, own_worktree: bool) -> Option<bool> {
    if !own_worktree {
        return None;
    }
    tokio::task::spawn_blocking(move || git_stdout(&cwd, &["status", "--porcelain"]).map(|out| !out.is_empty()))
        .await
        .ok()
        .flatten()
}

/// Points `branch` at `sha` in `dir`'s repository when `sha` is an ancestor-or-equal of the
/// branch tip's current value: the settle's one move of a lane branch, used only to name a
/// gated detached-HEAD commit the lane itself made, so the lander can find the sha on a ref.
/// A branch that advanced past `sha` on its own is left where the lane put it.
pub fn sync_branch_to(dir: &Path, branch: &str, sha: &str) {
    let reference = format!("refs/heads/{branch}");
    let Some(tip) = git_stdout(dir, &["rev-parse", "--verify", "--quiet", &reference]) else {
        return;
    };
    let tip = tip.trim();
    // Move only forward-or-equal: sha must descend from the tip, never rewind it.
    let forward = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["merge-base", "--is-ancestor", tip, sha])
        .status()
        .map_or(false, |status| status.success());
    if forward {
        let _ = git_stdout(dir, &["update-ref", &reference, sha, tip]);
    }
}

/// Hands the settle facts of a top-level lane to the one facts writer of the session archive the
/// daemon's archive pass writes, without waiting for the write. The commit count runs on the blocking
/// pool: the serve loop is single-threaded, and the count must be read before the worktree is retired.
pub async fn record_settle_facts(
    agent_dir: PathBuf,
    search: SessionSearchSettings,
    lane: String,
    cwd: PathBuf,
    facts: SettleFacts,
) {
    let queued = lane_facts::queue_write();
    let submitted = tokio::task::spawn_blocking(move || {
        submit_settle_facts(&agent_dir, &search, lane, &cwd, facts, queued)
    })
    .await;
    if let Err(error) = submitted {
        eprintln!("frank-daemon: settle facts submit did not finish: {error}");
    }
}

/// Writes the settle facts of a lane the daemon ended outside its turn: a restart kill, or a parked lane its
/// client cancelled. Neither has a worktree or a gate result to report, so only the cause and the land status
/// are written, and the upsert keeps any cause the lane already has.
pub async fn record_ended_facts(
    agent_dir: PathBuf,
    search: SessionSearchSettings,
    lane: String,
    settle_reason: Option<SettleReason>,
) {
    let facts = SettleFacts { settle_reason, gated: None, review: None, land_status: land_status(None), worktree_dirty: None, own_worktree: false };
    record_settle_facts(agent_dir, search, lane, PathBuf::new(), facts).await;
}

/// Writes what only the admission of `lane` knows: the experiment and arm it runs under, and how many other lanes ran
/// then. The one facts writer writes it, so the admission waits for no lock.
pub async fn record_admission_facts(agent_dir: PathBuf, search: SessionSearchSettings, lane: String, facts: LaneFacts) {
    let queued = lane_facts::queue_write();
    let submitted = tokio::task::spawn_blocking(move || {
        match session_archive::archive_path(&agent_dir, search.archive_path.as_deref()) {
            Ok(path) => lane_facts::submit_lane_facts(&path, search.archive_busy_timeout_ms, lane, facts, queued),
            Err(error) => eprintln!("frank-daemon: lane {lane} admission facts: {error:#}"),
        }
    })
    .await;
    if let Err(error) = submitted {
        eprintln!("frank-daemon: admission facts submit did not finish: {error}");
    }
}

/// What the archive takes from a lane's row beside its transcript. `state` is how the lane ended: the row of a lane
/// whose settle has not marked it yet still says running.
fn record_of(row: &Lane, state: LaneState) -> session_archive::LaneRecord {
    session_archive::LaneRecord {
        id: row.id.clone(),
        label: row.label.clone(),
        parent: row.parent.clone(),
        depth: Some(row.depth),
        seat: Some(row.seat.clone()),
        branch: row.branch.clone(),
        state: Some(state.as_str().to_owned()),
        error: row.error.clone(),
        report: row.report.clone(),
        transcript: row.transcript.as_deref().map(|p| p.to_string_lossy().into_owned()),
        head: row.head.clone(),
        profile: row.profile.clone(),
        write: row.write,
        revived_from: row.revived_from.clone(),
        started_at: row.started_at,
        settled_at: row.settled_at,
    }
}

/// The one thread that labels ended jobs, started on first use. A restart or a cancel ends many
/// lanes at once, and each job reads whole transcripts, so the jobs run one at a time on one
/// thread instead of each on a thread of its own.
fn label_writer() -> Option<&'static OrderedWriter> {
    static WRITER: OnceLock<Option<OrderedWriter>> = OnceLock::new();
    WRITER
        .get_or_init(|| {
            OrderedWriter::start("frank-job-labels")
                .inspect_err(|error| {
                    eprintln!("frank-daemon: cannot start the job labels thread: {error}");
                })
                .ok()
        })
        .as_ref()
}

/// Labels the job `lane` once it ended, on one thread that no settle waits for. `ending` is the state a settle
/// is about to give a row that still says running: the lanes under it are read before that settle, which can retire them
/// from the roster. A lane that is no job writes nothing. A daemon that stops before the write leaves it to the next
/// archive pass, which labels every job whose lanes changed.
pub fn record_job_labels(
    orch: &Rc<RefCell<Orch>>,
    agent_dir: PathBuf,
    settings: &Settings,
    index: Location,
    lane: &str,
    ending: Option<LaneState>,
) {
    let (records, mut repos) = {
        let orch = orch.borrow();
        let Some(row) = orch.lane(lane).filter(|row| row.transcript.is_some()) else { return };
        let ended = ending.filter(|_| row.state == LaneState::Running).unwrap_or(row.state);
        let mut records = vec![record_of(row, ended)];
        // Bounded by the roster's child edges, as `descendants_in_live` is.
        let mut at = 0;
        while at < records.len().min(orch.child_edge_bound()) {
            let children = orch.children_of(&records[at].id);
            records.extend(children.iter().map(|child| record_of(child, child.state)));
            at += 1;
        }
        // The main checkout first: the lane's worktree may be gone before the thread runs.
        let repos: Vec<PathBuf> = row.project.iter().chain(&row.cwd).cloned().collect();
        (records, repos)
    };
    repos.extend(settings.get::<TaskSettings>().claim_repo_paths(&agent_dir).unwrap_or_default());
    let search = settings.get::<SessionSearchSettings>().clone();
    let reviewer_seat = settings.get::<LanesSettings>().review_seat.clone();
    let trunk = frank_settings::land::trunk_ref(settings);
    let named = lane.to_owned();
    let Some(writer) = label_writer() else {
        eprintln!("frank-daemon: lane {lane} job labels: the labels thread could not start");
        return;
    };
    let queued = writer.submit(move || {
        let labelled = index.path().and_then(|metrics_db| {
            let inputs = LabelInputs { metrics_db: &metrics_db, repos: &repos, trunk: Some(&trunk) };
            archive_write(&agent_dir, &search, |conn, _, _| {
                label_ended_job(
                    conn,
                    &records,
                    &reviewer_seat,
                    frank_tools_lanes::tools::task::brief_check::playbook_of,
                    &inputs,
                )
            })
        });
        if let Err(error) = labelled {
            eprintln!("frank-daemon: lane {named} job labels: {error:#}");
        }
    });
    if queued.is_err() {
        eprintln!("frank-daemon: lane {lane} job labels: the labels thread is gone");
    }
}

pub async fn record_settle_review(
    orch: &Rc<RefCell<Orch>>,
    agent_dir: PathBuf,
    search: SessionSearchSettings,
    lane: String,
    state: LaneState,
) {
    let Some(row) = orch.borrow().lane(&lane).cloned() else { return };
    let Some(transcript) = row.transcript.clone() else { return };
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let named = lane.clone();
    let record = record_of(&row, state);
    let reviewer_seat = row.seat.clone();
    // The main checkout first: a reviewer's worktree may be gone before the trigger thread runs.
    let repo_dir = row.project.clone().or_else(|| row.cwd.clone());
    let workspace = workspace_of(&row);
    let written = tokio::task::spawn_blocking(move || {
        let written = write_settle_review(
            &agent_dir,
            &search,
            &lane,
            &transcript,
            &workspace,
            state.as_str(),
            now_ms,
            record,
            &reviewer_seat,
        );
        if let (Ok(session_archive::ReviewIngestOutcome::Ingested), Some(cwd)) = (&written, repo_dir) {
            // `cwd` is the checkout the queue scripts are looked up from.
            let head = session_archive::archive_path(&agent_dir, search.archive_path.as_deref())
                .and_then(|path| session_archive::open(&path, search.archive_busy_timeout_ms))
                .and_then(|conn| session_archive::review_pass_head(&conn, &lane));
            match head {
                // Queues a passed head now through ready_rescue, on its own thread so the settle never waits for python.
                Ok(Some(sha)) => {
                    let agent_dir = agent_dir.clone();
                    std::thread::spawn(move || session_archive::queue_ready_head(&agent_dir, &cwd, &sha));
                }
                Ok(None) => {}
                Err(error) => eprintln!("frank-daemon: lane {lane} settle review: passed head unreadable: {error:#}"),
            }
        }
        written
    })
    .await;
    match written {
        Ok(Ok(session_archive::ReviewIngestOutcome::Ingested | session_archive::ReviewIngestOutcome::NotApplicable)) => {}
        Ok(Ok(session_archive::ReviewIngestOutcome::Failed(error))) => {
            eprintln!("frank-daemon: lane {named} settle review: transcript unreadable, nothing ingested: {error:#}")
        }
        Ok(Err(error)) => eprintln!("frank-daemon: lane {named} settle review: {error:#}"),
        Err(error) => eprintln!("frank-daemon: settle review writer did not finish: {error}"),
    }
}

/// The lane's start on the `lane_runs` clock: the roster's `started_at` is whole seconds, and
/// `lane_runs.started_ms` is milliseconds.
fn started_ms_of(started_at: Option<u64>) -> Option<i64> {
    started_at.map(|secs| i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX))
}

/// One lane's settle state on its way to the settle state writer thread.
struct SettleStateWrite {
    path: PathBuf,
    busy_timeout_ms: u64,
    lane: String,
    transcript: PathBuf,
    workspace: String,
    state: LaneState,
    started_ms: Option<i64>,
    now_ms: i64,
    verifier: bool,
    record: session_archive::LaneRecord,
    verifier_seat: String,
    report_page_bytes: usize,
    reply: tokio::sync::oneshot::Sender<Result<Option<String>, String>>,
}

/// Lanes one settle state transaction marks. A burst ends many lanes at once, and one commit (with its
/// fsync) per batch of this size writes them all.
const SETTLE_STATE_BATCH: usize = 128;

/// The settle state writer of the archive at each path, started on first use. A restart or a cancel
/// ends many lanes at once: in place of a task per lane on the blocking pool, each contending for
/// the archive's write lock, one thread per archive opens it once and marks the lanes in batches,
/// in the order they settled.
static SETTLE_STATE_WRITERS: OnceLock<
    std::sync::Mutex<Vec<(PathBuf, tokio::sync::mpsc::UnboundedSender<SettleStateWrite>)>>,
> = OnceLock::new();

/// The sender of the settle state writer for the archive at `path`, starting the thread if needed.
fn settle_state_sender(path: &Path) -> Option<tokio::sync::mpsc::UnboundedSender<SettleStateWrite>> {
    let mut writers = SETTLE_STATE_WRITERS
        .get_or_init(|| std::sync::Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some((_, sender)) = writers.iter().find(|(known, _)| known == path) {
        return Some(sender.clone());
    }
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    let owned = path.to_path_buf();
    match std::thread::Builder::new()
        .name("frank-settle-state".to_owned())
        .spawn(move || run_settle_state_writer(owned, receiver))
    {
        Ok(_) => {
            writers.push((path.to_path_buf(), sender.clone()));
            Some(sender)
        }
        Err(error) => {
            eprintln!("frank-daemon: cannot start the settle state thread: {error}");
            None
        }
    }
}

/// The writer's loop: drain what is queued (up to [`SETTLE_STATE_BATCH`]), mark the plain lanes in one
/// transaction on the kept connection, and write a verifier lane through the verdict ingest in arrival
/// order. A locked archive keeps the batch and retries until its budget runs out.
fn run_settle_state_writer(path: PathBuf, mut receiver: tokio::sync::mpsc::UnboundedReceiver<SettleStateWrite>) {
    while let Some(first) = receiver.blocking_recv() {
        let mut batch = vec![first];
        while batch.len() < SETTLE_STATE_BATCH {
            match receiver.try_recv() {
                Ok(item) => batch.push(item),
                Err(_) => break,
            }
        }
        let mut plain: Vec<SettleStateWrite> = Vec::new();
        for item in batch {
            if item.verifier {
                flush_settle_states(&path, &mut plain);
                write_verifier_state(item);
            } else {
                plain.push(item);
            }
        }
        flush_settle_states(&path, &mut plain);
    }
}

/// Marks every plain lane in `items` settled in one transaction, then writes each one's report from
/// its final transcript (`session_archive::ingest_lane_report`), and answers each. A lane whose report
/// write finds the archive locked fails the whole attempt so [`archive_write_kept`] retries the batch.
fn flush_settle_states(path: &Path, items: &mut Vec<SettleStateWrite>) {
    if items.is_empty() {
        return;
    }
    let batch = std::mem::take(items);
    let busy_timeout_ms = batch[0].busy_timeout_ms;
    let transcripts: Vec<String> = batch
        .iter()
        .map(|item| item.transcript.to_string_lossy().into_owned())
        .collect();
    let marks: Vec<session_archive::SettledMark<'_>> = batch
        .iter()
        .zip(&transcripts)
        .map(|(item, transcript)| session_archive::SettledMark {
            lane: &item.lane,
            transcript,
            workspace: &item.workspace,
            state: item.state.as_str(),
            started_ms: item.started_ms,
            settled_ms: item.now_ms,
        })
        .collect();
    let written = archive_write_kept(path, busy_timeout_ms, |conn, _, recap| {
        session_archive::mark_lanes_settled(conn, &marks)?;
        let mut outcomes: Vec<anyhow::Result<()>> = Vec::with_capacity(batch.len());
        for item in &batch {
            recap(conn)?;
            let outcome = session_archive::ingest_lane_report(
                conn,
                &item.lane,
                &item.transcript,
                Some(&item.record),
                item.report_page_bytes,
            );
            match outcome {
                Err(error)
                    if session_archive::LostCause::of_error(&error)
                        == Some(session_archive::LostCause::DatabaseLock) =>
                {
                    return Err(error);
                }
                other => outcomes.push(other),
            }
        }
        Ok(outcomes)
    });
    match written {
        Ok(outcomes) => {
            for (item, outcome) in batch.into_iter().zip(outcomes) {
                let _ = item.reply.send(outcome.map(|()| None).map_err(|error| format!("{error:#}")));
            }
        }
        Err(error) => {
            let message = format!("{error:#}");
            for item in batch {
                let _ = item.reply.send(Err(message.clone()));
            }
        }
    }
}

/// Marks a verifier lane settled and writes its verdict row and report onto the archive.
fn write_verifier_state(item: SettleStateWrite) {
    let SettleStateWrite {
        path,
        busy_timeout_ms,
        lane,
        transcript,
        workspace,
        state,
        started_ms,
        now_ms,
        verifier: _,
        record,
        verifier_seat,
        report_page_bytes,
        reply,
    } = item;
    let written = archive_write_kept(&path, busy_timeout_ms, |conn, _, recap| {
        recap(conn)?;
        session_archive::mark_lane_settled(
            conn,
            &lane,
            &transcript.to_string_lossy(),
            &workspace,
            state.as_str(),
            started_ms,
            now_ms,
        )?;
        recap(conn)?;
        session_archive::ingest_verdict_lane(
            conn,
            &lane,
            &transcript,
            Some(&record),
            &verifier_seat,
            frank_tools_lanes::tools::task::brief_check::playbook_of,
            report_page_bytes,
        )
    });
    let _ = reply.send(written.map_err(|error| format!("{error:#}")));
}

/// Writes the state a lane settled with onto its `lane_runs` row, for every seat: the archive pass
/// refreshes that row only on its interval, so until then it would read `running`. A lane with no
/// transcript has no row the pass could refresh from; the pass writes it from the lane's record.
/// Every settled lane gets its `lane_runs.report` written here from its final transcript
/// (`session_archive::ingest_lane_report`). A verifier lane also gets its `verdict` row
/// (`session_archive::ingest_verdict_lane`), and a PASS head is queued on its own thread. The
/// write runs on the settle state thread ([`settle_state_sender`]), and the settle still waits for
/// its result.
pub async fn record_settle_state(
    orch: &Rc<RefCell<Orch>>,
    agent_dir: PathBuf,
    search: SessionSearchSettings,
    lane: String,
    state: LaneState,
    lanes: LanesSettings,
) {
    let Some(row) = orch.borrow().lane(&lane).cloned() else { return };
    let Some(transcript) = row.transcript.clone() else { return };
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let started_ms = started_ms_of(row.started_at);
    let workspace = workspace_of(&row);
    let verifier = row.seat == lanes.verifier_seat;
    let record = record_of(&row, state);
    // The main checkout first: the queue scripts are looked up from it.
    let repo_dir = row.project.clone().or_else(|| row.cwd.clone());
    let named = lane.clone();
    let path = match session_archive::archive_path(&agent_dir, search.archive_path.as_deref()) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("frank-daemon: lane {lane} settle state: {error:#}");
            return;
        }
    };
    let Some(sender) = settle_state_sender(&path) else {
        eprintln!("frank-daemon: lane {lane} settle state: the settle state thread could not start");
        return;
    };
    let (reply, ack) = tokio::sync::oneshot::channel();
    let item = SettleStateWrite {
        path,
        busy_timeout_ms: search.archive_busy_timeout_ms,
        lane,
        transcript,
        workspace,
        state,
        started_ms,
        now_ms,
        verifier,
        record,
        verifier_seat: lanes.verifier_seat.clone(),
        report_page_bytes: lanes.report_page_bytes,
        reply,
    };
    if sender.send(item).is_err() {
        eprintln!("frank-daemon: lane {named} settle state writer did not finish");
        return;
    }
    match ack.await {
        Ok(Ok(sha)) => {
            if let Some(sha) = sha
                && let Some(cwd) = repo_dir
            {
                std::thread::spawn(move || session_archive::queue_ready_head(&agent_dir, &cwd, &sha));
            }
        }
        Ok(Err(error)) => eprintln!("frank-daemon: lane {named} settle state: {error}"),
        Err(_) => eprintln!("frank-daemon: lane {named} settle state writer did not finish"),
    }
}

/// Writes one settle review through [`archive_write`], under its busy budget and retry. The two write steps
/// are the settle mark and the review ingest, which synthesizes the lane's stub row from its transcript and
/// `LaneRecord` (seat and label from the record, model and started_ms from the transcript). `archive_write`
/// re-caps the connection before each step from the budget still remaining.
fn write_settle_review(
    agent_dir: &Path,
    search: &SessionSearchSettings,
    lane: &str,
    transcript: &Path,
    workspace: &str,
    settled_state: &str,
    now_ms: i64,
    record: session_archive::LaneRecord,
    reviewer_seat: &str,
) -> anyhow::Result<session_archive::ReviewIngestOutcome> {
    let started_ms = started_ms_of(record.started_at);
    archive_write(agent_dir, search, |conn, deadline, recap| {
        recap(conn)?;
        session_archive::mark_lane_settled(conn, lane, &transcript.to_string_lossy(), workspace, settled_state, started_ms, now_ms)?;
        recap(conn)?;
        session_archive::ingest_review_lane(
            conn,
            lane,
            transcript,
            Some(settled_state),
            Some(&record),
            reviewer_seat,
            frank_tools_lanes::tools::task::brief_check::playbook_of,
            Some(deadline),
        )
    })
}

/// The workspace a lane's `lane_runs` row names: its project, else its cwd, or empty.
fn workspace_of(row: &Lane) -> String {
    row.project
        .clone()
        .or_else(|| row.cwd.clone())
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Runs one archive write under the settle's busy budget, retrying only a busy or locked archive. `write`
/// gets the open connection, the deadline the budget ends at, and `recap`, which re-caps the connection's
/// busy timeout from the budget still remaining; `write` calls it before each write step.
fn archive_write<T>(
    agent_dir: &Path,
    search: &SessionSearchSettings,
    write: impl Fn(&session_archive::Connection, Instant, &dyn Fn(&session_archive::Connection) -> anyhow::Result<()>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    const BUDGET: Duration = Duration::from_secs(120);
    const FIRST_BACKOFF: Duration = Duration::from_millis(250);
    const MAX_BACKOFF: Duration = Duration::from_secs(5);
    let started = Instant::now();
    let deadline = started + BUDGET;
    let mut backoff = FIRST_BACKOFF;
    loop {
        let remaining = BUDGET.saturating_sub(started.elapsed());
        let busy_timeout_ms = search
            .archive_busy_timeout_ms
            .min(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
        // Re-cap before each write step from the budget still remaining, so the per-wait busy timeout
        // cannot stack past the deadline across the write's steps.
        let recapped = |conn: &session_archive::Connection| -> anyhow::Result<()> {
            let left = BUDGET.saturating_sub(started.elapsed());
            let ms = search
                .archive_busy_timeout_ms
                .min(u64::try_from(left.as_millis()).unwrap_or(u64::MAX));
            conn.busy_timeout(Duration::from_millis(ms.min(i32::MAX as u64)))?;
            Ok(())
        };
        let attempt = session_archive::archive_path(agent_dir, search.archive_path.as_deref())
            .and_then(|path| session_archive::open(&path, busy_timeout_ms))
            .and_then(|conn| write(&conn, deadline, &recapped));
        match attempt {
            Ok(outcome) => return Ok(outcome),
            Err(error)
                if session_archive::LostCause::of_error(&error)
                    != Some(session_archive::LostCause::DatabaseLock) =>
            {
                return Err(error)
            }
            Err(error) => {
                let Some(sleep) = BUDGET
                    .checked_sub(started.elapsed())
                    .and_then(|left| left.checked_sub(Duration::from_millis(100)))
                    .filter(|left| !left.is_zero())
                else {
                    return Err(error);
                };
                std::thread::sleep(sleep.min(backoff));
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

// The settle state writer thread's open connection to the archive, kept between batches. Opening the
// archive runs its pragmas and schema checks, tens of milliseconds per lane; at 1,000 lanes ending at
// once that open, not the write, was the settle's wait. Only the one settle state thread calls this.
// (`archive_write_kept` below explains the budget and retry it shares with `archive_write`.)
thread_local! {
    static SETTLE_STATE_CONN: std::cell::RefCell<Option<(PathBuf, session_archive::Connection)>> =
        const { std::cell::RefCell::new(None) };
}

/// [`archive_write`] on this thread's kept connection (see [`SETTLE_STATE_CONN`]), with the same budget,
/// re-capped busy timeout and retry on a locked archive. A locked or failed attempt drops the connection
/// so the next attempt opens the archive afresh.
fn archive_write_kept<T>(
    path: &Path,
    busy_timeout_ms: u64,
    write: impl Fn(&session_archive::Connection, Instant, &dyn Fn(&session_archive::Connection) -> anyhow::Result<()>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    const BUDGET: Duration = Duration::from_secs(120);
    const FIRST_BACKOFF: Duration = Duration::from_millis(250);
    const MAX_BACKOFF: Duration = Duration::from_secs(5);
    let started = Instant::now();
    let deadline = started + BUDGET;
    let mut backoff = FIRST_BACKOFF;
    loop {
        let remaining = BUDGET.saturating_sub(started.elapsed());
        let busy_timeout_ms = busy_timeout_ms.min(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
        let recapped = |conn: &session_archive::Connection| -> anyhow::Result<()> {
            let left = BUDGET.saturating_sub(started.elapsed());
            let ms = busy_timeout_ms.min(u64::try_from(left.as_millis()).unwrap_or(u64::MAX));
            conn.busy_timeout(Duration::from_millis(ms.min(i32::MAX as u64)))?;
            Ok(())
        };
        let attempt = SETTLE_STATE_CONN.with(|held| -> anyhow::Result<T> {
            let mut slot = held.borrow_mut();
            if !matches!(slot.as_ref(), Some((open, _)) if open == path) {
                *slot = None;
                *slot = Some((path.to_path_buf(), session_archive::open(path, busy_timeout_ms)?));
            }
            let Some((_, conn)) = slot.as_ref() else {
                anyhow::bail!("the settle state archive connection was not opened");
            };
            conn.busy_timeout(Duration::from_millis(busy_timeout_ms.min(i32::MAX as u64)))?;
            write(conn, deadline, &recapped)
        });
        match attempt {
            Ok(outcome) => return Ok(outcome),
            Err(error)
                if session_archive::LostCause::of_error(&error)
                    != Some(session_archive::LostCause::DatabaseLock) =>
            {
                SETTLE_STATE_CONN.with(|held| *held.borrow_mut() = None);
                return Err(error);
            }
            Err(error) => {
                SETTLE_STATE_CONN.with(|held| *held.borrow_mut() = None);
                let Some(sleep) = BUDGET
                    .checked_sub(started.elapsed())
                    .and_then(|left| left.checked_sub(Duration::from_millis(100)))
                    .filter(|left| !left.is_zero())
                else {
                    return Err(error);
                };
                std::thread::sleep(sleep.min(backoff));
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

fn submit_settle_facts(
    agent_dir: &Path,
    search: &SessionSearchSettings,
    lane: String,
    cwd: &Path,
    facts: SettleFacts,
    queued: QueuedWrite,
) {
    let path = match session_archive::archive_path(agent_dir, search.archive_path.as_deref()) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("frank-daemon: lane {lane} settle facts: {error:#}");
            return;
        }
    };
    let (gated_sha, gate_status) = facts.gated.map_or((None, None), |(sha, status)| (Some(sha), status));
    let commits_ahead = if facts.own_worktree {
        git_stdout(cwd, &["rev-list", "--count", "HEAD", "--not", "--remotes=origin"])
            .and_then(|stdout| stdout.trim().parse::<i64>().ok())
    } else {
        None
    };
    let lane_facts = LaneFacts {
        settle_reason: facts.settle_reason,
        land_status: Some(facts.land_status),
        gate_status,
        gated_sha,
        worktree_dirty: facts.worktree_dirty,
        review_passes: facts.review.map(|(passes, _)| passes),
        review_fails: facts.review.map(|(_, fails)| fails),
        commits_ahead,
        ..LaneFacts::default()
    };
    lane_facts::submit_lane_facts(&path, search.archive_busy_timeout_ms, lane, lane_facts, queued);
}

/// The repository's git dir shared by every worktree, read from the lane's worktree `cwd` before the
/// settle retires that worktree. The lane branch lives there, so the push below needs no worktree.
pub fn lane_git_dir(cwd: &Path, timeout: Duration, poll: Duration) -> Result<PathBuf, String> {
    git_text(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        timeout,
        poll,
    )
    .map(|dir| PathBuf::from(dir.trim()))
}

/// Pushes the lane's branch `frank/lane/<id>` from the repository at `git_dir` to `origin` when it
/// holds commits past `start`, the commit the branch started on (`lanes.pushOnSettle`). The settle
/// never calls it for a lane whose approval mode is `project`, which sends nothing out without a yes. It runs on
/// its own thread, so the settle never waits for the network; each git call is killed after
/// `timeout`, as the vault push is. The push never forces: a rejected, failed or killed push is
/// logged, and nothing else changes. When the settle saved leftovers to `frank/wip/<id>` (`on_wip`),
/// that ref is pushed too, on the same thread, so the commit the handover names reaches origin. `branch`
/// is the lane row's branch, or `None` for the id-derived `frank/lane/<id>`. `wip_owner` names the
/// wip ref's lane: the workspace owner the leftover save wrote under, which a revived lane shares with its origin.
pub fn push_lane_branch(
    git_dir: PathBuf,
    lane: String,
    branch: Option<&str>,
    start: String,
    trunk: String,
    timeout: Duration,
    poll: Duration,
    on_wip: bool,
    wip_owner: String,
) {
    let branch = branch.map(str::to_owned);
    std::thread::spawn(move || {
        let branch = super::git_peer::workspace_branch(branch.as_deref(), &lane);
        if let Err(error) = push_branch_if_ahead(&git_dir, &branch, &start, &trunk, timeout, poll) {
            eprintln!("frank-daemon: lane {lane} branch push: {error}");
        }
        if on_wip {
            let wip = super::git_peer::wip_branch(&wip_owner);
            if let Err(error) = push_branch_if_ahead(&git_dir, &wip, &start, &trunk, timeout, poll) {
                eprintln!("frank-daemon: lane {lane} wip branch push: {error}");
            }
        }
    });
}

/// [`push_lane_branch`] on the caller's blocking pool, returning the push's failure. A settle that
/// must name the pushed head in its result waits on this; a lane whose branch holds nothing past
/// `start` is `Ok`.
pub fn push_lane_branch_now(
    git_dir: &Path,
    branch: &str,
    start: &str,
    trunk: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<(), String> {
    push_branch_if_ahead(git_dir, branch, start, trunk, timeout, poll)
}

/// Whether the repository of `cwd` has an `origin` remote, by git's configuration.
pub fn has_origin(cwd: &Path, timeout: Duration, poll: Duration) -> bool {
    git_text(cwd, &["remote", "get-url", "origin"], timeout, poll).is_ok()
}

/// Pushes `branch` from the repository at `repo` to `origin` when it holds a commit that no
/// remote-tracking branch of `origin` has. `Ok(true)` pushed it; `Ok(false)` found it already on
/// `origin`, so a second run pushes nothing. The push never forces. (The settle push below uses
/// the narrower own-ref rule instead; this revive path keeps the any-remote-ref count.)
pub fn push_branch_to_origin(repo: &Path, branch: &str, timeout: Duration, poll: Duration) -> Result<bool, String> {
    let source = format!("refs/heads/{branch}");
    let ahead = git_text(repo, &["rev-list", "--count", &source, "--not", "--remotes=origin"], timeout, poll)?;
    if ahead.trim() == "0" {
        return Ok(false);
    }
    let refspec = format!("{source}:{source}");
    git_text(repo, &["push", "--quiet", "origin", &refspec], timeout, poll).map(|_| true)
}

/// Pushes `branch` from the repository at `repo` to `origin` when the lane's own commits count
/// past `start` is non-zero; a second run pushes nothing. Own commits are
/// `refs/heads/<branch> --not <exclusions>`, where each exclusion is included only when it
/// verifies: `start` when `start^{commit}` resolves (a missing or bad recorded start is simply
/// excluded, never an error that blocks the push), this branch's own `origin` ref
/// (`refs/remotes/origin/<branch>`), and `trunk` only when it resolves under
/// `refs/remotes/origin/` (a local trunk ref is never excluded). No upstream is consulted: a
/// non-`origin` upstream must never exclude this lane's commits, and the push target stays
/// `origin` regardless. The push never forces.
fn push_branch_if_ahead(
    cwd: &Path,
    branch: &str,
    start: &str,
    trunk: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<(), String> {
    let source = format!("refs/heads/{branch}");
    // Own commits exclude `start`, this branch's own `origin` ref, and an `origin` trunk: `--not start`
    // alone counts commits a lane only fast-forwarded to when the trunk moved past `start`, and a
    // commit already on `origin/save/<branch>`-style refs would count as new under `--remotes=origin`
    // (which also excluded commits this lane reached only via another branch's remote ref). Only the
    // own ref and an `origin` trunk, when they verify, are excluded alongside a verified `start`. No
    // upstream is consulted: a non-`origin` upstream must never exclude this lane's commits, and the
    // push target stays `origin` regardless.
    let own_ref = format!("refs/remotes/origin/{branch}");
    let start_commit = format!("{start}^{{commit}}");
    let mut excluded: Vec<&str> = Vec::new();
    // A start that is a local branch name (`lanes.reviewBase` substituted for an unrecorded start)
    // is never excluded either: at the lane tip it would suppress the push just like a local trunk.
    let start_is_local_ref = git_text(cwd, &["rev-parse", "--verify", "--quiet", "--symbolic-full-name", start], timeout, poll)
        .map(|name| name.trim().starts_with("refs/heads/"))
        .unwrap_or(false);
    if !start_is_local_ref && git_text(cwd, &["rev-parse", "--verify", "--quiet", &start_commit], timeout, poll).is_ok() {
        excluded.push(start);
    }
    if git_text(cwd, &["rev-parse", "--verify", "--quiet", &own_ref], timeout, poll).is_ok() {
        excluded.push(&own_ref);
    }
    if let Ok(full_name) = git_text(
        cwd,
        &["rev-parse", "--verify", "--quiet", "--symbolic-full-name", trunk],
        timeout,
        poll,
    ) && full_name.trim().starts_with("refs/remotes/origin/")
    {
        excluded.push(trunk);
    }
    let mut rev_list: Vec<&str> = vec!["rev-list", "--count", &source];
    if !excluded.is_empty() {
        rev_list.push("--not");
        rev_list.extend(excluded);
    }
    let ahead = git_text(cwd, &rev_list, timeout, poll)?;
    if ahead.trim() == "0" {
        return Ok(());
    }
    let refspec = format!("{source}:{source}");
    git_text(cwd, &["push", "--quiet", "origin", &refspec], timeout, poll).map(drop)
}

/// How long the group of a timed-out git call has after SIGTERM before SIGKILL, and how long its
/// pipes are still read after git has ended.
const GIT_STOP_GRACE_MS: u64 = 800;
const GIT_STOP_GRACE: Duration = Duration::from_millis(GIT_STOP_GRACE_MS);

/// What was read of a pipe so far, and whether the read reached the pipe's end.
#[derive(Default)]
struct Kept {
    bytes: Vec<u8>,
    ended: bool,
}

/// A pipe that keeps each chunk as it is read, so what git wrote is there even while a process it
/// left behind holds the pipe open and the read has not ended.
struct KeptPipe<R> {
    pipe: R,
    kept: Arc<Mutex<Kept>>,
}

impl<R: Read> Read for KeptPipe<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.pipe.read(buf)?;
        let mut kept = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.bytes.extend_from_slice(&buf[..read]);
        kept.ended = read == 0;
        Ok(read)
    }
}

/// [`read_pipe`] on a [`KeptPipe`]: the bytes read so far, and the channel that answers at the end.
fn keep_pipe(pipe: Option<impl Read + Send + 'static>) -> (Arc<Mutex<Kept>>, mpsc::Receiver<String>) {
    let kept = Arc::new(Mutex::new(Kept::default()));
    let ended = read_pipe(pipe.map(|pipe| KeptPipe { pipe, kept: Arc::clone(&kept) }));
    (kept, ended)
}

/// A git command [`run_git`] ran to its own end, whatever its exit status.
pub(crate) struct GitEnd {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    /// Whether git took all of its input and its stdout was read to the end. When it is false,
    /// `stdout` may be cut short.
    pub(crate) whole: bool,
}

/// One git command in `cwd` with no credential prompt and no hooks, ended by [`run_git`] when `timeout`
/// passes: its stdout, or its stderr as the error. The push runs unattended at every settle, so a
/// repo's pre-push hook must not run here.
fn git_text(cwd: &Path, args: &[&str], timeout: Duration, poll: Duration) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.hooksPath=/dev/null"])
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    let end = run_git(&mut command, &format!("git {}", args[0]), &[], timeout, poll)?;
    if end.status.success() {
        Ok(String::from_utf8_lossy(&end.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&end.stderr).trim().to_owned())
    }
}

/// Runs the git `command`, which errors call `name`, in a process group of its own that is ended when
/// `timeout` passes, so the helpers git started go with it. That timeout is an error; every exit status
/// is returned for the caller to judge. `input` goes to git's stdin, and an empty `input` leaves the
/// stdin `command` has. Both output pipes are read while git runs and for at most [`GIT_STOP_GRACE`]
/// after it ends; a helper that still holds one then is left alive.
pub(crate) fn run_git(
    command: &mut Command,
    name: &str,
    input: &[u8],
    timeout: Duration,
    poll: Duration,
) -> Result<GitEnd, String> {
    use std::io::Write as _;
    if !input.is_empty() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let pgid = Pgid::new(child.id()).ok_or("git has no process id")?;
    let (stdout, stdout_ended) = keep_pipe(child.stdout.take());
    let (stderr, stderr_ended) = keep_pipe(child.stderr.take());
    // Written on a thread of its own: a git that stops reading would hold the write past the deadline.
    let fed = child.stdin.take().map(|mut stdin| {
        let input = input.to_vec();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(stdin.write_all(&input).is_ok());
        });
        receiver
    });
    // Not tracked: a tracked group is killed once its daemon is gone, and a push running when the
    // daemon stops has to finish.
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
            break status;
        }
        if Instant::now() >= deadline {
            // SIGTERM first, so git removes its lock files; SIGKILL then ends what is left.
            term_group(pgid);
            let grace = Instant::now() + GIT_STOP_GRACE;
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < grace {
                std::thread::sleep(poll.min(GIT_STOP_GRACE));
            }
            kill_group(pgid);
            let _ = child.wait();
            return Err(format!("{name} passed {}s and was killed", timeout.as_secs()));
        }
        std::thread::sleep(poll);
    };
    let read_until = Instant::now() + GIT_STOP_GRACE;
    for ended in [stdout_ended, stderr_ended] {
        // A timeout is a helper holding the pipe: what git wrote is kept either way.
        let _ = ended.recv_timeout(read_until.saturating_duration_since(Instant::now()));
    }
    let fed = fed.is_none_or(|fed| {
        fed.recv_timeout(read_until.saturating_duration_since(Instant::now())).unwrap_or(false)
    });
    let kept = |pipe: &Mutex<Kept>| std::mem::take(&mut *pipe.lock().unwrap_or_else(PoisonError::into_inner));
    let stdout = kept(&stdout);
    Ok(GitEnd {
        status,
        stdout: stdout.bytes,
        stderr: kept(&stderr).bytes,
        whole: fed && stdout.ended,
    })
}

pub struct LaneSettle {
    orch: Rc<RefCell<Orch>>,
    /// The daemon scope this lane's processes stop under.
    scope: String,
    lane: String,
    workspace: Option<LaneWorkspace>,
    /// `gate.scratchRoot`, which [`keep_if_revivable`] retires a completed lane's verifier scratch under.
    scratch_root: String,
    /// `daemon.releaseFreePagesGapSecs` when `daemon.releaseFreePages` is on: the settle returns
    /// freed heap pages to the OS, with that gap between trims. `None` when it is off.
    release_free_pages: Option<Duration>,
    /// The grace a process the lane left behind gets after SIGTERM, before SIGKILL, when a drop
    /// without a settle stops them (`bash.killGraceMs`).
    kill_grace: Duration,
    reap_stop: bool,
    settled: bool,
}

impl LaneSettle {
    pub fn new(
        orch: Rc<RefCell<Orch>>,
        scope: String,
        lane: impl Into<String>,
        workspace: Option<LaneWorkspace>,
        scratch_root: String,
        release_free_pages: Option<Duration>,
        kill_grace: Duration,
    ) -> Self {
        Self {
            orch,
            scope,
            lane: lane.into(),
            workspace,
            scratch_root,
            release_free_pages,
            kill_grace,
            reap_stop: true,
            settled: false,
        }
    }

    pub(super) fn with_reap_stop(mut self, reap_stop: bool) -> Self {
        self.reap_stop = reap_stop;
        self
    }

    /// Mark the lane terminal with `outcome` and return `report` for the caller to post to the
    /// owner. Returns `None` and changes nothing when the lane was already terminal.
    pub fn settle(mut self, outcome: LaneOutcome, report: Option<String>) -> Option<String> {
        self.settled = true;
        self.release(outcome, report)
    }

    fn release(&mut self, outcome: LaneOutcome, report: Option<String>) -> Option<String> {
        let running = self
            .orch
            .borrow()
            .lane(&self.lane)
            .is_some_and(|lane| lane.state == LaneState::Running);
        let posted = if running {
            // A completed lane keeps its claims: its own complete call decides them.
            let releases = !matches!(outcome, LaneOutcome::Completed);
            self.orch
                .borrow_mut()
                .settle(&self.lane, outcome, report.as_deref());
            if releases {
                release_claims(&self.lane);
            }
            report
        } else {
            None
        };
        // An ended lane's workspace drops its whole lane dir: unsaved work is saved to a verified
        // bundle first, and `frank lane revive` recreates the worktree from the branch with the wip
        // commit reapplied. The workspace goes after the row is terminal, so retiring its lane dir
        // never holds a lane open. Dropping it only hands the dir to the thread that retires it, so
        // this settle, which runs on the daemon's event loop, returns without waiting for a delete.
        keep_if_revivable(
            &self.orch.borrow(),
            &self.lane,
            self.workspace.as_mut(),
            &self.scratch_root,
        );
        // A held lane's children still run its kits and hold its build; its release settles again through here.
        if !self.orch.borrow().held(&self.lane) {
            reap_lane_kits(&self.scope, &self.lane, self.kill_grace, self.reap_stop);
        }
        drop(self.workspace.take());
        if let Some(gap) = self.release_free_pages {
            heap_release::release_free_pages(gap);
        }
        posted
    }
}

impl Drop for LaneSettle {
    fn drop(&mut self) {
        if !self.settled {
            // The task ended before its settle, so the lane's processes stop on their own thread: the stop
            // polls with a blocking sleep, and this drop runs on the daemon's executor.
            spawn_stop_lane(self.scope.clone(), self.lane.clone(), self.kill_grace);
            self.reap_stop = true;
            self.release(
                LaneOutcome::Failed("lane task dropped before it settled".to_owned()),
                None,
            );
        }
    }
}

