//! The facts a lane records at settle, or at the event that produces each one. Each is a typed column on
//! `lane_runs` through the `lane_facts` table. The enumerated facts are Rust enums that serialize to
//! the fixed strings `docs/sessions.md` lists. A fact no code path knows stays NULL; no fact is parsed from
//! report text.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use frank_session::session::lane_report::verdict_word;
use frank_session::session::store::read_header;
use frank_session::session::store_caps::resolve_transcript;
use frank_settings::session_search::SessionSearchSettings;
use rusqlite::{Connection, Transaction, TransactionBehavior, named_params};

use super::{head_identity::{same_commit, sha_key_range}, review::finding_blocks};

/// What a lane was spawned to deliver. Set at spawn from the task's `deliverable` field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliverableKind {
    Code,
    Vault,
    Verify,
    Research,
    Pr,
}

impl DeliverableKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Vault => "vault",
            Self::Verify => "verify",
            Self::Research => "research",
            Self::Pr => "pr",
        }
    }

    /// The value a task's `deliverable` field names, or `None` for any other string.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "code" => Self::Code,
            "vault" => Self::Vault,
            "verify" => Self::Verify,
            "research" => Self::Research,
            "pr" => Self::Pr,
            _ => return None,
        })
    }

    /// The `deliverable:` line this kind adds to a brief, led by the newline that ends the line before it.
    pub fn brief_line(self) -> String {
        format!("\ndeliverable: {}", self.as_str())
    }

    /// The kind a brief's `deliverable:` line names, or `None` when no line names a known kind. The
    /// spawner appends its line after the goal, so the last line wins over one the goal quotes.
    pub fn from_brief(task: &str) -> Option<Self> {
        let name = task.lines().rev().find_map(|line| line.strip_prefix("deliverable:"))?;
        Self::parse(name.trim())
    }
}

/// How a lane's READY commit left the land path. `PushedElsewhere` is the lane whose work went to a
/// `target_repo` other than this checkout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandStatus {
    Landed,
    HeldReview,
    Stale,
    Refused,
    NotAttempted,
    PushedElsewhere,
    /// A pull request was opened for a person to merge: the head is not on trunk, so it did not land.
    PullRequest,
}

impl LandStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Landed => "landed",
            Self::HeldReview => "held_review",
            Self::Stale => "stale",
            Self::Refused => "refused",
            Self::NotAttempted => "not_attempted",
            Self::PushedElsewhere => "pushed-elsewhere",
            Self::PullRequest => "pull_request",
        }
    }
}

/// The gate verdict on the lane's gated sha.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateStatus {
    Green,
    Red,
    Absent,
    Unrun,
    Timeout,
    Nocheck,
}

impl GateStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Red => "red",
            Self::Absent => "absent",
            Self::Unrun => "unrun",
            Self::Timeout => "timeout",
            Self::Nocheck => "nocheck",
        }
    }
}

/// Why a lane's turn ended the way it did, written at settle from the typed lane outcome: the
/// classifier's decidable causes (cancel, budget, daemon-restart kill, unreadable replies, no yield)
/// as one persisted fact instead of words in the error column a later attempt can overwrite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettleReason {
    Cancelled,
    Budget,
    RestartKilled,
    BadReplies,
    EndedWithoutYield,
}

impl SettleReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Budget => "budget",
            Self::RestartKilled => "restart_killed",
            Self::BadReplies => "bad_replies",
            Self::EndedWithoutYield => "ended_without_yield",
        }
    }
}

/// The facts one event writes. `None` leaves the column as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaneFacts {
    pub deliverable_kind: Option<DeliverableKind>,
    pub target_repo: Option<String>,
    pub land_status: Option<LandStatus>,
    pub gate_status: Option<GateStatus>,
    pub gated_sha: Option<String>,
    pub worktree_dirty: Option<bool>,
    pub commits_ahead: Option<i64>,
    pub review_passes: Option<i64>,
    pub review_fails: Option<i64>,
    pub settle_reason: Option<SettleReason>,
    /// The experiment and arm the lane was spawned under.
    pub experiment: Option<String>,
    pub arm: Option<String>,
    /// How many other lanes were running when this one was admitted.
    pub agents_running_at_start: Option<i64>,
}

/// The facts table. A fact is written by the event that knows it, which may run before the archive pass has
/// read the lane's transcript, so the facts are keyed by lane alone. `COPY_LANE_FACTS` moves them onto
/// `lane_runs` on each pass; the upsert writes only the columns a fact sets, under the rules on `record_lane_facts`.
/// The three admission facts stay here: only `job_labels` reads them.
pub(super) const LANE_FACTS_DDL: &str = "CREATE TABLE IF NOT EXISTS lane_facts (
  lane TEXT PRIMARY KEY, deliverable_kind TEXT, target_repo TEXT, land_status TEXT, gate_status TEXT,
  gated_sha TEXT, worktree_dirty INTEGER, commits_ahead INTEGER, review_passes INTEGER,
  review_fails INTEGER, settle_reason TEXT, experiment TEXT, arm TEXT, agents_running_at_start INTEGER,
  updated_at_ms INTEGER NOT NULL);";

/// The fact columns `lane_runs` gains on a database written before them; NULL on an older row.
pub(super) const COLUMNS: [(&str, &str, &str); 14] = [
    // The facts table itself predates settle_reason on an existing archive; `open`'s column loop
    // alters whichever table a row names, so both tables gain it there.
    ("lane_facts", "settle_reason", "TEXT"),
    ("lane_facts", "experiment", "TEXT"),
    ("lane_facts", "arm", "TEXT"),
    ("lane_facts", "agents_running_at_start", "INTEGER"),
    ("lane_runs", "deliverable_kind", "TEXT"),
    ("lane_runs", "target_repo", "TEXT"),
    ("lane_runs", "land_status", "TEXT"),
    ("lane_runs", "gate_status", "TEXT"),
    ("lane_runs", "gated_sha", "TEXT"),
    ("lane_runs", "worktree_dirty", "INTEGER"),
    ("lane_runs", "commits_ahead", "INTEGER"),
    ("lane_runs", "review_passes", "INTEGER"),
    ("lane_runs", "review_fails", "INTEGER"),
    ("lane_runs", "settle_reason", "TEXT"),
];

/// Writes `facts` for `lane`. A column the facts leave `None` keeps its stored value, so the spawn event and
/// the settle event each write only their own columns. Two rules keep the facts true across settles: a
/// `not_attempted` land status only fills an empty one, so a real landing result is never replaced by it; and
/// `gate_status` is written with `gated_sha` as one pair, so a status never names a different sha than it
/// was checked on. A `settle_reason` only fills an empty one, so a revived lane's second settle never erases
/// the first attempt's cause.
pub fn record_lane_facts(
    conn: &Connection,
    lane: &str,
    facts: &LaneFacts,
    now_ms: i64,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO lane_facts (lane, deliverable_kind, target_repo, land_status, gate_status, gated_sha,
           worktree_dirty, commits_ahead, review_passes, review_fails, settle_reason, experiment, arm,
           agents_running_at_start, updated_at_ms)
         VALUES (:lane, :deliverable_kind, :target_repo, :land_status, :gate_status, :gated_sha,
           :worktree_dirty, :commits_ahead, :review_passes, :review_fails, :settle_reason, :experiment, :arm,
           :agents_running_at_start, :now)
         ON CONFLICT(lane) DO UPDATE SET
           deliverable_kind = COALESCE(excluded.deliverable_kind, lane_facts.deliverable_kind),
           target_repo = COALESCE(excluded.target_repo, lane_facts.target_repo),
           land_status = CASE WHEN excluded.land_status = 'not_attempted'
             THEN COALESCE(lane_facts.land_status, excluded.land_status)
             ELSE COALESCE(excluded.land_status, lane_facts.land_status) END,
           gate_status = CASE WHEN excluded.gated_sha IS NULL THEN lane_facts.gate_status ELSE excluded.gate_status END,
           gated_sha = COALESCE(excluded.gated_sha, lane_facts.gated_sha),
           worktree_dirty = COALESCE(excluded.worktree_dirty, lane_facts.worktree_dirty),
           commits_ahead = COALESCE(excluded.commits_ahead, lane_facts.commits_ahead),
           review_passes = COALESCE(excluded.review_passes, lane_facts.review_passes),
           review_fails = COALESCE(excluded.review_fails, lane_facts.review_fails),
           settle_reason = CASE WHEN lane_facts.settle_reason IS NULL OR lane_facts.settle_reason = ''
             THEN excluded.settle_reason ELSE lane_facts.settle_reason END,
           experiment = COALESCE(excluded.experiment, lane_facts.experiment),
           arm = COALESCE(excluded.arm, lane_facts.arm),
           agents_running_at_start = COALESCE(excluded.agents_running_at_start, lane_facts.agents_running_at_start),
           updated_at_ms = excluded.updated_at_ms",
        named_params! {
            ":lane": lane,
            ":now": now_ms,
            ":deliverable_kind": facts.deliverable_kind.map(DeliverableKind::as_str),
            ":target_repo": facts.target_repo,
            ":land_status": facts.land_status.map(LandStatus::as_str),
            ":gate_status": facts.gate_status.map(GateStatus::as_str),
            ":gated_sha": facts.gated_sha,
            ":worktree_dirty": facts.worktree_dirty,
            ":commits_ahead": facts.commits_ahead,
            ":review_passes": facts.review_passes,
            ":review_fails": facts.review_fails,
            ":settle_reason": facts.settle_reason.map(SettleReason::as_str),
            ":experiment": facts.experiment,
            ":arm": facts.arm,
            ":agents_running_at_start": facts.agents_running_at_start,
        },
    )?;
    Ok(())
}

/// Items a writer's queue holds: the memory bound on facts kept while the archive is locked.
const WRITER_QUEUE: usize = 65536;
/// Items one writer transaction takes.
const WRITER_BATCH: usize = 256;

/// One lane's facts on their way to the writer thread.
struct Submitted {
    lane: String,
    facts: LaneFacts,
    /// When the facts were enqueued, so a kept batch keeps the time of the event.
    now_ms: i64,
    _queued: QueuedWrite,
}

/// One writer thread per archive path, as `sessions_writer` keeps.
static FACT_WRITERS: OnceLock<Mutex<Vec<(PathBuf, SyncSender<Submitted>)>>> = OnceLock::new();

/// The sender of the writer thread owning the facts connection to the archive at `path`.
fn facts_writer(path: &Path, busy_timeout_ms: u64) -> SyncSender<Submitted> {
    let mut writers = FACT_WRITERS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if let Some((_, sender)) = writers.iter().find(|(known, _)| known == path) {
        return sender.clone();
    }
    let (sender, receiver) = sync_channel(WRITER_QUEUE);
    let owned = path.to_path_buf();
    match std::thread::Builder::new()
        .name("frank-facts-writer".to_owned())
        .spawn(move || run_facts_writer(&owned, receiver, busy_timeout_ms))
    {
        Ok(_) => writers.push((path.to_path_buf(), sender.clone())),
        // The receiver went with the closure, so the submitter sees a gone writer and reports the facts.
        Err(error) => eprintln!("frank-daemon: cannot start the lane facts writer: {error}"),
    }
    sender
}

/// Queues `facts` for `lane` on the one writer of the archive at `path` and returns without waiting for
/// the write. Blocking context only: a full queue is waited on for up to `busy_timeout_ms`, after which
/// the facts are printed and dropped. `queued` counts the write until it is done.
pub fn submit_lane_facts(
    path: &Path,
    busy_timeout_ms: u64,
    lane: String,
    facts: LaneFacts,
    queued: QueuedWrite,
) {
    let sender = facts_writer(path, busy_timeout_ms);
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let mut item = Submitted { lane, facts, now_ms, _queued: queued };
    let started = Instant::now();
    let budget = Duration::from_millis(busy_timeout_ms.min(i32::MAX as u64));
    loop {
        let (returned, why) = match sender.try_send(item) {
            Ok(()) => break,
            Err(TrySendError::Full(returned)) if started.elapsed() < budget => {
                item = returned;
                std::thread::sleep(super::LOCK_POLL);
                continue;
            }
            Err(TrySendError::Full(returned)) => (returned, "the writer queue is full"),
            Err(TrySendError::Disconnected(returned)) => (returned, "the writer is gone"),
        };
        eprintln!(
            "frank-daemon: lane {} settle facts dropped, {why}: {:?}",
            returned.lane, returned.facts
        );
        return;
    }
    wait_for_writes_at_stop(budget);
}

/// A normal daemon stop drops the tokio runtime, which would end the process with facts still queued.
/// A task that never finishes is dropped there, and its guard holds the stop until they are written.
fn wait_for_writes_at_stop(budget: Duration) {
    struct StopWait(Duration);
    impl Drop for StopWait {
        fn drop(&mut self) {
            let started = Instant::now();
            while pending_writes() > 0 && started.elapsed() < self.0 {
                std::thread::sleep(super::LOCK_POLL);
            }
            let n = pending_writes();
            if n > 0 {
                eprintln!("frank-daemon: stopping with {n} lane facts writes still queued; they are lost");
            }
        }
    }
    static SPAWNED: Once = Once::new();
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    SPAWNED.call_once(|| {
        let guard = StopWait(budget);
        runtime.spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
    });
}

/// The writer's loop: one connection, a transaction per batch, in arrival order. A locked archive keeps
/// the batch and retries until it is written; any other failure reports and drops it.
fn run_facts_writer(path: &Path, receiver: Receiver<Submitted>, busy_timeout_ms: u64) {
    let mut conn: Option<Connection> = None;
    while let Ok(first) = receiver.recv() {
        let mut batch = vec![first];
        batch.extend(receiver.try_iter().take(WRITER_BATCH - 1));
        let mut blocked = false;
        loop {
            let written = match conn.take() {
                Some(open) => Ok(open),
                None => super::open(path, busy_timeout_ms),
            }
            .and_then(|open| write_batch(conn.insert(open), &batch));
            let Err(error) = written else { break };
            if super::LostCause::of_error(&error) != Some(super::LostCause::DatabaseLock) {
                for item in &batch {
                    eprintln!("frank-daemon: lane {} settle facts: {error:#}", item.lane);
                }
                conn = None;
                break;
            }
            if !blocked {
                blocked = true;
                eprintln!(
                    "frank-daemon: lane settle facts kept while the archive is locked ({} queued in this batch)",
                    batch.len()
                );
            }
            std::thread::sleep(super::LOCK_POLL);
        }
    }
}

fn write_batch(conn: &Connection, batch: &[Submitted]) -> anyhow::Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for item in batch {
        record_lane_facts(&tx, &item.lane, &item.facts, item.now_ms)?;
    }
    tx.commit()?;
    Ok(())
}

/// Writes handed to the blocking pool or a facts writer that have not finished.
static PENDING_WRITES: AtomicUsize = AtomicUsize::new(0);

/// Counts a write until the guard drops: ran, failed, or was dropped before it started. The caller holds
/// one across the blocking work, so [`await_pending_writes`] sees it.
pub struct QueuedWrite(());

impl Drop for QueuedWrite {
    fn drop(&mut self) {
        PENDING_WRITES.fetch_sub(1, Ordering::SeqCst);
        // Wake every waiter (a reload and a handover can wait at once); `await_pending_writes`
        // registers before it reads the counter, so a waiter that is not yet parked still sees the count.
        WRITE_DONE.notify_waiters();
    }
}

/// Woken each time a queued write ends.
static WRITE_DONE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Waits until every queued write has ended or the archive busy timeout has passed, so an exit or an
/// exec does not lose them. Returns the writes still pending, and prints that count when there are any:
/// a write kept by a locked archive can outlast the wait.
pub async fn await_pending_writes(search: &SessionSearchSettings) -> usize {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(search.archive_busy_timeout_ms);
    loop {
        // Register before reading the counter: `notify_waiters` wakes only registered waiters, so a
        // write that ends between the read and the await cannot be missed.
        let written = WRITE_DONE.notified();
        tokio::pin!(written);
        written.as_mut().enable();
        if pending_writes() == 0 {
            break;
        }
        if tokio::time::timeout_at(deadline, written).await.is_err() {
            break;
        }
    }
    let n = pending_writes();
    if n > 0 {
        eprintln!(
            "frank-daemon: {n} lane facts writes still queued after {} ms; they are lost if this process exits now",
            search.archive_busy_timeout_ms
        );
    }
    n
}

/// How many queued lane-fact writes are still running. [`await_pending_writes`] reads it; a write counts
/// from [`queue_write`]'s guard until whoever holds the guard has written it.
pub fn pending_writes() -> usize {
    PENDING_WRITES.load(Ordering::SeqCst)
}

/// Counts one queued write until its guard drops. A caller hands the guard to the blocking task that
/// writes or submits, so the count falls whether that task runs, fails or is dropped unstarted.
pub fn queue_write() -> QueuedWrite {
    PENDING_WRITES.fetch_add(1, Ordering::SeqCst);
    QueuedWrite(())
}

/// Copies each lane's stored facts onto its `lane_runs` row. A fact the table does not hold leaves the column
/// as it is. The archive pass runs it after the upsert, so a row written later still gets its facts.
/// The review counts are not copied: [`count_reviews`] owns those columns.
pub(super) const COPY_LANE_FACTS: &str = "UPDATE lane_runs SET
  deliverable_kind = COALESCE((SELECT f.deliverable_kind FROM lane_facts f WHERE f.lane = lane_runs.lane), deliverable_kind),
  target_repo = COALESCE((SELECT f.target_repo FROM lane_facts f WHERE f.lane = lane_runs.lane), target_repo),
  land_status = COALESCE((SELECT f.land_status FROM lane_facts f WHERE f.lane = lane_runs.lane), land_status),
  gate_status = CASE WHEN (SELECT f.gated_sha FROM lane_facts f WHERE f.lane = lane_runs.lane) IS NULL THEN gate_status
    ELSE (SELECT f.gate_status FROM lane_facts f WHERE f.lane = lane_runs.lane) END,
  gated_sha = COALESCE((SELECT f.gated_sha FROM lane_facts f WHERE f.lane = lane_runs.lane), gated_sha),
  worktree_dirty = COALESCE((SELECT f.worktree_dirty FROM lane_facts f WHERE f.lane = lane_runs.lane), worktree_dirty),
  commits_ahead = COALESCE((SELECT f.commits_ahead FROM lane_facts f WHERE f.lane = lane_runs.lane), commits_ahead),
  settle_reason = COALESCE((SELECT f.settle_reason FROM lane_facts f WHERE f.lane = lane_runs.lane), settle_reason)
WHERE EXISTS (SELECT 1 FROM lane_facts f WHERE f.lane = lane_runs.lane)";

/// Names the seat of each lane row that has none from the `childComposition` in its transcript's header, the
/// seat the lane ran as. It reads the first line only, plain or compressed, so it also names a row no lane
/// record names any more. A row whose header names no seat, or whose transcript cannot be read, keeps none
/// and is read again on the next pass. Returns the rows named.
pub(super) fn fill_header_seats(conn: &Connection) -> rusqlite::Result<usize> {
    let unnamed = conn
        .prepare("SELECT lane, transcript FROM lane_runs WHERE (seat IS NULL OR seat = '') AND transcript <> ''")?
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Every header is read before the write lock is taken.
    let named: Vec<(String, String)> = unnamed
        .into_iter()
        .filter_map(|(lane, transcript)| {
            let header = read_header(&resolve_transcript(Path::new(&transcript))?)?;
            let seat = header.child_composition?.seat.filter(|seat| !seat.is_empty())?;
            Some((lane, seat))
        })
        .collect();
    if named.is_empty() {
        return Ok(0);
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for (lane, seat) in &named {
        tx.execute("UPDATE lane_runs SET seat = ?2 WHERE lane = ?1", [lane, seat])?;
    }
    tx.commit()?;
    Ok(named.len())
}

/// Derives each lane's `review_passes` and `review_fails` from the `review_runs` rows on its `ready_sha`, one
/// per review run: PASS passes, FAIL fails, FINDINGS fails when a finding blocks and passes when none does.
/// Any other word, and a FINDINGS with no finding rows, counts for neither. A review head shorter than a
/// full `ready_sha` counts when it is a prefix of it, at least 7 characters long, and a prefix of no other
/// `ready_sha`. A lane with no counted review keeps what it holds (NULL if it never had a count), so a
/// re-run gives the same result and a later review updates it. Returns the lanes rewritten.
pub(super) fn count_reviews(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute_batch("CREATE INDEX IF NOT EXISTS review_runs_head ON review_runs(head_sha)")?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut derived: HashMap<String, (i64, i64)> = HashMap::new();
    {
        // CROSS JOIN keeps lane_runs outer: one pass over it, an index range per lane (`head_identity`). A review
        // head shorter than a full `ready_sha` counts only when every lane it matches names the same sha.
        let mut runs = tx.prepare(concat!(
            "WITH short AS MATERIALIZED (\
             SELECT l.lane, r.id, r.verdict_line, lower(l.ready_sha) AS sha FROM lane_runs l CROSS JOIN review_runs r ON ",
            sha_key_range!("r.head_sha", "l.ready_sha"), " AND ", same_commit!("r.head_sha", "l.ready_sha"),
            " WHERE length(l.ready_sha) = 40 AND length(r.head_sha) < 40) \
             SELECT l.lane, r.id, r.verdict_line FROM lane_runs l CROSS JOIN review_runs r ON ",
            sha_key_range!("r.head_sha", "l.ready_sha"), " AND ", same_commit!("r.head_sha", "l.ready_sha"),
            " WHERE length(r.head_sha) >= length(l.ready_sha) \
             UNION ALL \
             SELECT lane, id, verdict_line FROM short \
             WHERE id IN (SELECT id FROM short GROUP BY id HAVING min(sha) = max(sha))",
        ))?;
        let mut priorities = tx.prepare("SELECT priority FROM review_findings WHERE run_id = ?1")?;
        let mut rows = runs.query([])?;
        while let Some(row) = rows.next()? {
            let verdict_line: Option<String> = row.get(2)?;
            let passed = match verdict_line.as_deref().and_then(verdict_word).as_deref() {
                Some("PASS") => true,
                Some("FAIL") => false,
                Some("FINDINGS") => {
                    let found = priorities
                        .query_map([row.get::<_, i64>(1)?], |finding| finding.get::<_, Option<String>>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    if found.is_empty() {
                        continue;
                    }
                    !found.iter().any(|priority| finding_blocks(priority.as_deref()))
                }
                _ => continue,
            };
            let counts = derived.entry(row.get(0)?).or_default();
            if passed {
                counts.0 += 1;
            } else {
                counts.1 += 1;
            }
        }
    }
    // Only rows that differ are written. A lane with no counted review is left as it is.
    let mut written = 0;
    {
        let mut update = tx.prepare(
            "UPDATE lane_runs SET review_passes = ?2, review_fails = ?3 \
             WHERE lane = ?1 AND (review_passes IS NOT ?2 OR review_fails IS NOT ?3)",
        )?;
        for (lane, (passes, fails)) in derived {
            written += update.execute(rusqlite::params![lane, passes, fails])?;
        }
    }
    tx.commit()?;
    Ok(written)
}
