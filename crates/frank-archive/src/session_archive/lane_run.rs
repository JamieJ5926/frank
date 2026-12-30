use super::brief_lines::{ask_of_brief, issue_of_brief};
use super::lane_facts::DeliverableKind;
use super::lane_waits::{LaneWaits, lane_waits};
use super::tool_rows::{ToolRow, calls_by_id, tool_call_rows, tool_kinds};
use super::*;
use frank_session::session::lane_report::shown_report;
use frank_session::session::store_caps::resolve_transcript;
use frank_types::Purpose;
use regex::Regex;
use std::borrow::Cow;
use std::sync::LazyLock;

/// One lane transcript's row, upserted by `lane`. `lane` is the matching `LaneRecord`'s id, else the
/// spawn ledger's lane for the transcript, else the literal `session:<session id>` for a lane nothing
/// else names. The landing pass owns the landing columns; an upsert invalidates them only if the
/// READY sha no longer names the same commit.
#[derive(Default)]
pub(super) struct LaneRun {
    pub(super) lane: String,
    session_id: String,
    pub(super) transcript: String,
    pub(super) source: String,
    pub(super) workspace: String,
    label: Option<String>,
    pub(super) parent: Option<String>,
    depth: Option<i64>,
    pub(super) seat: Option<String>,
    /// No lane record or spawn ledger names the seat, so `seat` holds the header's, which a stored row's outranks.
    seat_from_header: bool,
    /// What the first brief's `deliverable:` and `repo:` lines name; they only fill an empty column.
    deliverable_kind: Option<&'static str>,
    target_repo: Option<String>,
    playbook: Option<String>,
    unit: Option<String>,
    branch: Option<String>,
    model: Option<String>,
    model_calls: i64,
    models: Option<String>,
    thinking: Option<String>,
    planner_children: i64,
    reviewer_children: i64,
    other_children: i64,
    child_states: String,
    tool_calls: i64,
    tool_time_ms: i64,
    tool_time: String,
    model_time_ms: i64,
    wall_ms: Option<i64>,
    input_tokens: i64,
    output_tokens: i64,
    cached_tokens: i64,
    total_tokens: i64,
    cost_nano: i64,
    rule_violations: String,
    pub(super) state: Option<String>,
    pub(super) error: Option<String>,
    ready_sha: Option<String>,
    /// When the lane first reported READY for `ready_sha`; `None` with no READY or no transcript to read it from.
    ready_at_ms: Option<i64>,
    issue: Option<i64>,
    ask: Option<i64>,
    // Whether `ask` was read from the lane's transcript; a stub built from a roster record leaves it false.
    ask_checked: bool,
    started_ms: Option<i64>,
    queued_at_ms: Option<i64>,
    cost_source: String,
    /// The setup the run named: its pinned profile, else the profile its own transcript applied last. A run with
    /// no setup chosen, or one that applied only `default`, has none.
    profile: Option<String>,
    build_sha: Option<String>,
    seat_text_sha: Option<String>,
    head: Option<String>,
    claimed_head: Option<String>,
    seat_write: bool,
    outcome_rule: i64,
    report_routine: bool, report_blocked: bool, accepted_yield: Option<&'static str>, pr_url: Option<String>, // Integer seconds of the lane retro's wait attribution; `None` is unknown and written as NULL.
    waits: LaneWaits,
    /// The stored `report`. `None` leaves it to `backfill_lane_reports`; only `rebuild_lost_rows` and
    /// `job_labels::refresh_lane` (which keeps a settle-written one) set it.
    pub(super) report: Option<String>,
    /// The upstream PR urls the report names, the `lane_prs` rows the lane keeps.
    pub(super) prs: Vec<PrLink>,
    pub(super) tool_rows: Vec<ToolRow>,
}

/// One upstream PR url a lane's report names: a `lane_prs` row.
pub(super) struct PrLink {
    repo: String,
    number: i64,
    url: String,
}

/// The archive pass clock predates the roster read. An incoming `running` snapshot supersedes a
/// settle only when the pass began or the transcript ends after the stored settle clock.
macro_rules! after_settle {
    () => {
        "(excluded.updated_at_ms > lane_runs.updated_at_ms OR \
          COALESCE(excluded.started_ms, 0) + COALESCE(excluded.wall_ms, 0) > lane_runs.updated_at_ms)"
    };
}

/// The same rearm the roster records: a settled row actually returns to running.
macro_rules! rearmed {
    () => {
        concat!("lane_runs.state IN ('completed', 'failed', 'cancelled', 'budget') AND excluded.state = 'running' AND ", after_settle!())
    };
}

/// Keep derived landing columns only for the READY commit they described. The landing pass can
/// then derive them again for a new READY without relying on an earlier run of the same lane.
macro_rules! keep_landing_for {
    ($ready:literal) => {
        concat!(
            "landed = CASE WHEN ", super::head_identity::same_commit!("lane_runs.ready_sha", $ready), " THEN landed ELSE 0 END, ",
            "landed_sha = CASE WHEN landed <> 0 AND ", super::head_identity::same_commit!("lane_runs.ready_sha", $ready), " THEN landed_sha END, ",
            "landed_at_ms = CASE WHEN landed <> 0 AND ", super::head_identity::same_commit!("lane_runs.ready_sha", $ready), " THEN landed_at_ms END, "
        )
    };
}

/// The `lane_runs` upsert. A bigger transcript from the same settled run can raise `wall_ms` but
/// must not clear its failure classification.
const LANE_UPSERT: &str = concat!("
INSERT INTO lane_runs (lane, session_id, transcript, source, workspace, label, parent, depth,
  seat, playbook, unit, branch, model, model_calls, models, thinking, planner_children,
  reviewer_children, other_children, child_states, tool_calls, tool_time_ms, tool_time,
  model_time_ms, wall_ms, input_tokens, output_tokens, cached_tokens, total_tokens, cost_nano,
  rule_violations, state, error, ready_sha, ready_at_ms, issue, ask, ask_checked, started_ms, queued_at_ms, cost_source, updated_at_ms, profile,
  build_sha, seat_text_sha, head, claimed_head, seat_write, report_routine, report_blocked, accepted_yield, pr_url, outcome_rule,
  child_wait_s, slot_wait_s, load_wait_s, gate_s, idle_s, job_wait_s, report, deliverable_kind, target_repo)
VALUES (:lane, :session_id, :transcript, :source, :workspace, :label, :parent, :depth, :seat,
  :playbook, :unit, :branch, :model, :model_calls, :models, :thinking, :planner_children,
  :reviewer_children, :other_children, :child_states, :tool_calls, :tool_time_ms, :tool_time,
  :model_time_ms, :wall_ms, :input_tokens, :output_tokens, :cached_tokens, :total_tokens,
  :cost_nano, :rule_violations, :state, :error, :ready_sha, :ready_at_ms, :issue, :ask, :ask_checked, :started_ms, :queued_at_ms, :cost_source,
  :updated_at_ms, :profile, :build_sha, :seat_text_sha, :head, :claimed_head, :seat_write,
  :report_routine, :report_blocked, :accepted_yield, :pr_url, :outcome_rule, :child_wait_s, :slot_wait_s, :load_wait_s,
  :gate_s, :idle_s, :job_wait_s, :report, :deliverable_kind, :target_repo)
ON CONFLICT(lane) DO UPDATE SET session_id = excluded.session_id, transcript = excluded.transcript,
  source = excluded.source, workspace = excluded.workspace, label = excluded.label,
  parent = excluded.parent, depth = excluded.depth, seat = excluded.seat,
  playbook = excluded.playbook, unit = COALESCE(excluded.unit, lane_runs.unit), branch = excluded.branch,
  model = excluded.model, model_calls = excluded.model_calls, models = excluded.models,
  thinking = excluded.thinking, planner_children = excluded.planner_children,
  reviewer_children = excluded.reviewer_children, other_children = excluded.other_children,
  child_states = excluded.child_states, tool_calls = excluded.tool_calls,
  tool_time_ms = excluded.tool_time_ms, tool_time = excluded.tool_time,
  model_time_ms = excluded.model_time_ms, wall_ms = MAX(COALESCE(excluded.wall_ms, lane_runs.wall_ms), COALESCE(lane_runs.wall_ms, 0)),
  input_tokens = excluded.input_tokens, output_tokens = excluded.output_tokens,
  cached_tokens = excluded.cached_tokens, total_tokens = excluded.total_tokens,
  cost_nano = excluded.cost_nano, rule_violations = excluded.rule_violations,
  state = CASE WHEN excluded.state = 'running' AND lane_runs.state <> 'running' AND NOT ", after_settle!(), " THEN lane_runs.state ELSE excluded.state END, error = excluded.error, ready_sha = excluded.ready_sha,
  ready_at_ms = COALESCE(excluded.ready_at_ms, CASE WHEN ", super::head_identity::same_commit!("lane_runs.ready_sha", "excluded.ready_sha"), " THEN lane_runs.ready_at_ms END),
  ", keep_landing_for!("excluded.ready_sha"), "
  issue = excluded.issue, ask = excluded.ask, ask_checked = excluded.ask_checked,
  started_ms = excluded.started_ms, queued_at_ms = excluded.queued_at_ms,
  cost_source = excluded.cost_source,
  updated_at_ms = excluded.updated_at_ms, profile = excluded.profile,
  build_sha = excluded.build_sha, seat_text_sha = excluded.seat_text_sha, head = excluded.head,
  claimed_head = excluded.claimed_head, seat_write = excluded.seat_write,
  report_routine = excluded.report_routine, report_blocked = excluded.report_blocked, accepted_yield = excluded.accepted_yield, pr_url = excluded.pr_url,
  outcome_rule = excluded.outcome_rule,
  child_wait_s = COALESCE(excluded.child_wait_s, lane_runs.child_wait_s),
  slot_wait_s = COALESCE(excluded.slot_wait_s, lane_runs.slot_wait_s),
  load_wait_s = COALESCE(excluded.load_wait_s, lane_runs.load_wait_s),
  gate_s = COALESCE(excluded.gate_s, lane_runs.gate_s),
  idle_s = COALESCE(excluded.idle_s, lane_runs.idle_s),
  job_wait_s = COALESCE(excluded.job_wait_s, lane_runs.job_wait_s),
  failure_class = CASE WHEN ", rearmed!(), " THEN NULL ELSE lane_runs.failure_class END,
  failure_cause = CASE WHEN ", rearmed!(), " THEN NULL ELSE lane_runs.failure_cause END,
  -- A settled lane keeps the report its settle wrote; the pass's own run carries none and the pass
  -- backfills any settled row whose report is NULL. A row whose new state is 'running' clears it, on
  -- the same guard as `state` above (a stored terminal state kept after settle is not running).
  report = CASE WHEN excluded.state = 'running' AND (lane_runs.state IS NULL OR lane_runs.state = 'running' OR ", after_settle!(), ") THEN excluded.report ELSE COALESCE(excluded.report, lane_runs.report) END,
  deliverable_kind = COALESCE(lane_runs.deliverable_kind, excluded.deliverable_kind),
  target_repo = COALESCE(lane_runs.target_repo, excluded.target_repo)");

/// Matches a `reason="rule_violation"` tag, the interrupt the chat writes into a user message.
const RULE_VIOLATION: &str = r#"reason="rule_violation""#;

/// A GitHub pull request url a report names: the lane pushed its work to another repository. Its captures are
/// `owner/repo` and the pull request number, as `pr_links` reads them.
static PR_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"https://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/pull/([0-9]+)").expect("static pattern is valid"));

/// The `HEAD <sha>` line a report names for the commit it left, on its own line. Blanks stay on the line, so
/// a bare `HEAD` followed by a hex word on the next line does not name a commit.
static REPORT_HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^HEAD[ \t]+([0-9a-fA-F]{7,40})\b").expect("static pattern is valid"));

/// A landed row is completed and holds no failure. `running` and `unknown` states stay as they are.
const LANDED_HOLDS_NO_FAILURE: &str = "UPDATE lane_runs SET \
state = CASE WHEN state IN ('failed', 'cancelled', 'budget') THEN 'completed' ELSE state END, \
failure_class = NULL, failure_cause = NULL \
WHERE landed = 1 AND (state IN ('failed', 'cancelled', 'budget') OR failure_class IS NOT NULL OR failure_cause IS NOT NULL)";

/// Makes every landed row agree with its landing flag: the landing marks in `session_archive.rs` set
/// `landed = 1` after the transcript upserts, and the daemon settle can write `failed` over a landed row.
/// `failure_class` and `failure_cause` are written by `tools/lane-success.py`; a landing or a revive clears them.
pub(super) fn reconcile_landed(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(LANDED_HOLDS_NO_FAILURE, [])
}

/// Copies onto lane `?2` what only the `session:` row of session `?1` holds, before that row is deleted: the
/// landing (only for the same READY), delivery and settle columns, each pair taken together. `error`, `issue` and
/// `accepted_yield` are written by the upsert from what the transcript and record still say, which may be less than
/// an earlier build read: where the upsert wrote none, the value lane `?2` held before it (`?3`, `?4`, `?5`) stands,
/// else the `session:` row's. A `no-result:` error is derived again by each pass, so it is not copied. The usage
/// counts keep the larger value, so a rebuild that read less than the row it replaces does not lower them.
/// The four measured waits (child, slot, load and job) are carried too, each only where lane `?2` has none.
/// `outcome_check` is cleared with its basis, since a stub's hold no transcript fact: `cache_git_outcomes` derives the
/// row again in this pass, landed or not; on a landed row it fills only what is still empty.
const CARRY_SESSION_ROW: &str = concat!("
UPDATE lane_runs SET error = COALESCE(lane_runs.error, ?3, CASE WHEN o.error NOT LIKE 'no-result: state %' THEN o.error END),
  issue = COALESCE(lane_runs.issue, ?4, o.issue),
  accepted_yield = COALESCE(lane_runs.accepted_yield, ?5, o.accepted_yield),
  landed = CASE WHEN ", super::head_identity::same_commit!("lane_runs.ready_sha", "o.ready_sha"), " THEN MAX(lane_runs.landed, o.landed) ELSE lane_runs.landed END,
  landed_sha = CASE WHEN lane_runs.landed = 1 THEN lane_runs.landed_sha WHEN ", super::head_identity::same_commit!("lane_runs.ready_sha", "o.ready_sha"), " THEN o.landed_sha END,
  landed_at_ms = CASE WHEN lane_runs.landed = 1 THEN lane_runs.landed_at_ms WHEN ", super::head_identity::same_commit!("lane_runs.ready_sha", "o.ready_sha"), " THEN o.landed_at_ms END,
  delivered_by = COALESCE(lane_runs.delivered_by, o.delivered_by), pushed_to = COALESCE(lane_runs.pushed_to, o.pushed_to),
  deliverable_kind = COALESCE(lane_runs.deliverable_kind, o.deliverable_kind),
  target_repo = COALESCE(lane_runs.target_repo, o.target_repo), land_status = COALESCE(lane_runs.land_status, o.land_status),
  gate_status = CASE WHEN COALESCE(lane_runs.gate_status, lane_runs.gated_sha) IS NULL THEN o.gate_status ELSE lane_runs.gate_status END,
  gated_sha = CASE WHEN COALESCE(lane_runs.gate_status, lane_runs.gated_sha) IS NULL THEN o.gated_sha ELSE lane_runs.gated_sha END,
  worktree_dirty = COALESCE(lane_runs.worktree_dirty, o.worktree_dirty), commits_ahead = COALESCE(lane_runs.commits_ahead, o.commits_ahead),
  review_passes = COALESCE(lane_runs.review_passes, o.review_passes), review_fails = COALESCE(lane_runs.review_fails, o.review_fails),
  settle_reason = COALESCE(lane_runs.settle_reason, o.settle_reason),
  model_calls = MAX(lane_runs.model_calls, o.model_calls), tool_calls = MAX(lane_runs.tool_calls, o.tool_calls),
  input_tokens = MAX(lane_runs.input_tokens, o.input_tokens), output_tokens = MAX(lane_runs.output_tokens, o.output_tokens),
  cached_tokens = MAX(lane_runs.cached_tokens, o.cached_tokens), total_tokens = MAX(lane_runs.total_tokens, o.total_tokens),
  cost_nano = MAX(lane_runs.cost_nano, o.cost_nano),
  child_wait_s = COALESCE(lane_runs.child_wait_s, o.child_wait_s), slot_wait_s = COALESCE(lane_runs.slot_wait_s, o.slot_wait_s),
  load_wait_s = COALESCE(lane_runs.load_wait_s, o.load_wait_s), job_wait_s = COALESCE(lane_runs.job_wait_s, o.job_wait_s),
  outcome_basis = NULL, outcome_check = NULL
FROM (SELECT * FROM lane_runs WHERE lane = 'session:' || ?1) AS o WHERE lane_runs.lane = ?2 AND lane_runs.lane <> o.lane");

/// The names of the rows `upsert_lane` deletes: every other row of session `?1` than lane `?2`.
const REPLACED_LANES: &str = "SELECT lane FROM lane_runs WHERE session_id = ?1 AND lane != ?2";

/// Copies the rows of `table` that `filter` matches, whole, into `<table>_twins_backup`, which it creates on first use
/// and widens to any column `table` has gained since. `filter` binds `?1` to the session id and `?2` to the lane.
fn back_up(tx: &Transaction<'_>, table: &str, filter: &str, run: &LaneRun) -> rusqlite::Result<()> {
    let backup = format!("{table}_twins_backup");
    tx.execute(&format!("CREATE TABLE IF NOT EXISTS {backup} AS SELECT * FROM {table} WHERE 0"), [])?;
    let mut columns_of = tx.prepare_cached("SELECT name FROM pragma_table_info(?1)")?;
    let mut names = |table: &str| -> rusqlite::Result<Vec<String>> {
        columns_of.query_map(params![table], |row| row.get(0))?.collect()
    };
    let columns = names(table)?;
    let held: HashSet<String> = names(&backup)?.into_iter().collect();
    for column in columns.iter().filter(|column| !held.contains(*column)) {
        tx.execute(&format!("ALTER TABLE {backup} ADD COLUMN \"{column}\""), [])?;
    }
    if table == "lane_runs" {
        tx.execute(
            "CREATE INDEX IF NOT EXISTS lane_runs_twins_backup_lane ON lane_runs_twins_backup(lane)",
            [],
        )?;
    }
    let listed = columns.iter().map(|column| format!("\"{column}\"")).collect::<Vec<_>>().join(", ");
    tx.execute(&format!("INSERT INTO {backup} ({listed}) SELECT {listed} FROM {table} WHERE {filter}"), params![run.session_id, run.lane])?;
    Ok(())
}

/// What lane `run.lane` held in the columns `CARRY_SESSION_ROW` fills, before the upsert writes over them.
#[derive(Default)]
struct HeldValues {
    error: Option<String>,
    issue: Option<i64>,
    accepted_yield: Option<String>,
}

/// Before `upsert_lane` deletes or rewrites anything: when it is about to delete a row of `run`'s session under
/// another name, copies that row, the lane's own row as it stands, their `lane_prs` rows and the `session:` name's
/// review rows into the `*_twins_backup` tables, in the same transaction, so a mistake can be undone. A later pass
/// finds the other row gone and copies nothing.
fn keep_replaced_rows(tx: &Transaction<'_>, run: &LaneRun) -> rusqlite::Result<HeldValues> {
    let replaces: bool = tx
        .prepare_cached(&format!("SELECT EXISTS({REPLACED_LANES})"))?
        .query_row(params![run.session_id, run.lane], |row| row.get(0))?;
    if !replaces {
        return Ok(HeldValues::default());
    }
    let both = format!("lane IN ({REPLACED_LANES}) OR lane = ?2");
    let twin_reviews = format!("run_key IN ({REPLACED_LANES} AND lane = 'session:' || ?1)");
    back_up(tx, "lane_runs", &both, run)?;
    back_up(tx, "lane_prs", &both, run)?;
    back_up(tx, "review_runs", &twin_reviews, run)?;
    back_up(tx, "review_findings", &format!("run_id IN (SELECT id FROM review_runs WHERE {twin_reviews})"), run)?;
    let held = tx
        .query_row("SELECT error, issue, accepted_yield FROM lane_runs WHERE lane = ?1", params![run.lane], |row| {
            Ok(HeldValues { error: row.get(0)?, issue: row.get(1)?, accepted_yield: row.get(2)? })
        })
        .optional()?;
    Ok(held.unwrap_or_default())
}

/// Upserts one lane row. Returns whether the lane was new: a rewrite of the row it already held
/// does not count as added. A transcript whose row was keyed another way (an earlier pass wrote it
/// under the `session:` fallback before a record named it) loses that older row, with its `lane_prs`
/// rows, so one transcript keeps one set of rows; what only the fallback row held is carried over first
/// (`CARRY_SESSION_ROW`) and every row it deletes is copied whole first (`keep_replaced_rows`). A revived lane shares its session with the lane it
/// revives: that earlier row and its `lane_prs` rows are removed too, but review rows are removed only
/// under the `session:` fallback name (`delete_renamed_reviews`).
pub(super) fn upsert_lane(tx: &Transaction<'_>, run: &LaneRun, now_ms: i64) -> rusqlite::Result<bool> {
    let existed: i64 = tx.query_row("SELECT COUNT(*) FROM lane_runs WHERE lane = ?1", params![run.lane], |row| row.get(0))?;
    let held = keep_replaced_rows(tx, run)?;
    delete_renamed_reviews(tx, run)?;
    tx.execute("DELETE FROM lane_prs WHERE lane IN (SELECT lane FROM lane_runs WHERE session_id = ?1 AND lane != ?2)", params![run.session_id, run.lane])?;
    // The report decides the set: the rows are rewritten from it on every write of the lane's row.
    tx.execute("DELETE FROM lane_prs WHERE lane = ?1", params![run.lane])?;
    for link in &run.prs {
        tx.execute("INSERT OR IGNORE INTO lane_prs (lane, repo, pr_number, url) VALUES (?1, ?2, ?3, ?4)", params![run.lane, link.repo, link.number, link.url])?;
    }
    tx.execute(
        LANE_UPSERT,
        named_params! {
            ":lane": run.lane,
            ":session_id": run.session_id,
            ":transcript": run.transcript,
            ":source": run.source,
            ":workspace": run.workspace,
            ":label": run.label,
            ":parent": run.parent,
            ":depth": run.depth,
            ":seat": run.seat,
            ":playbook": run.playbook,
            ":unit": run.unit,
            ":branch": run.branch,
            ":model": run.model,
            ":model_calls": run.model_calls,
            ":models": run.models,
            ":thinking": run.thinking,
            ":planner_children": run.planner_children,
            ":reviewer_children": run.reviewer_children,
            ":other_children": run.other_children,
            ":child_states": run.child_states,
            ":tool_calls": run.tool_calls,
            ":tool_time_ms": run.tool_time_ms,
            ":tool_time": run.tool_time,
            ":model_time_ms": run.model_time_ms,
            ":wall_ms": run.wall_ms,
            ":input_tokens": run.input_tokens,
            ":output_tokens": run.output_tokens,
            ":cached_tokens": run.cached_tokens,
            ":total_tokens": run.total_tokens,
            ":cost_nano": run.cost_nano,
            ":rule_violations": run.rule_violations,
            ":state": run.state,
            ":error": run.error,
            ":ready_sha": run.ready_sha,
            ":ready_at_ms": run.ready_at_ms,
            ":issue": run.issue,
            ":ask": run.ask,
            ":ask_checked": run.ask_checked,
            ":started_ms": run.started_ms,
            ":queued_at_ms": run.queued_at_ms,
            ":cost_source": run.cost_source,
            ":updated_at_ms": now_ms,
            ":profile": run.profile,
            ":build_sha": run.build_sha,
            ":seat_text_sha": run.seat_text_sha,
            ":head": run.head,
            ":claimed_head": run.claimed_head,
            ":seat_write": run.seat_write,
            ":report_routine": run.report_routine,
            ":report_blocked": run.report_blocked,
            ":accepted_yield": run.accepted_yield,
            ":pr_url": run.pr_url,
            ":outcome_rule": run.outcome_rule,
            ":child_wait_s": run.waits.child_wait_s,
            ":slot_wait_s": run.waits.slot_wait_s,
            ":load_wait_s": run.waits.load_wait_s,
            ":gate_s": run.waits.gate_s,
            ":idle_s": run.waits.idle_s,
            ":job_wait_s": run.waits.job_wait_s,
            ":report": run.report,
            ":deliverable_kind": run.deliverable_kind,
            ":target_repo": run.target_repo,
        },
    )?;
    tx.execute(CARRY_SESSION_ROW, params![run.session_id, run.lane, held.error, held.issue, held.accepted_yield])?;
    tx.execute("DELETE FROM lane_runs WHERE session_id = ?1 AND lane != ?2", params![run.session_id, run.lane])?;
    Ok(existed == 0)
}

/// The `session:` rows an older build wrote from a compressed transcript, whose upsert deleted the lane's own row.
/// `rebuild_lost_rows` counts here what one pass did with them.
#[derive(Debug, Default)]
pub struct LaneRepair {
    /// Lanes whose full row was read again from the transcript.
    pub rebuilt: usize,
    /// Lanes past this pass's byte budget or lane limit, left for a later one.
    pub waiting: usize,
    /// Lanes whose transcript could not be read: they keep the row they have.
    pub unreadable: Class,
    /// Rows that neither a lane record nor a lane row on the plain path can name: they stay.
    pub unrecorded: usize,
}

impl LaneRepair {
    /// The line a pass prints, or `None` when the archive holds no such row.
    pub(super) fn line(&self) -> Option<String> {
        let Self { rebuilt, waiting, unreadable, unrecorded } = self;
        if rebuilt + waiting + unreadable.count + unrecorded == 0 {
            return None;
        }
        let example = unreadable.first.as_ref().map(|path| format!(" (e.g. {path})")).unwrap_or_default();
        Some(format!(
            "lane repair: {rebuilt} rebuilt, {waiting} left for a later pass; session: rows of compressed transcripts kept: \
             {} unreadable{example}, {unrecorded} with no lane record",
            unreadable.count
        ))
    }
}

/// The most lanes one pass rebuilds, so the repair holds the archive lock for about a minute. `backfill_bytes` does not
/// bound that time: each rebuilt row is its own commit, synced to disk, and `commit_then_leave_gap` then sleeps as long
/// again, so a 3 KB transcript costs as much as a large one (143 ms a lane measured on a busy host, 571 s for 4,000).
const REPAIR_LANES_PER_PASS: usize = 400;

/// Appends to `runs` the full row of each lane that lost it to a `session:` row on its compressed transcript: a
/// record names the transcript, and the lane has no row or only the stub of its record; or no record names it and a row
/// under a lane name holds the plain path, so the two become one row under that name. The upsert of a run
/// deletes the `session:` row, so each lane is read once; its report is taken from the same read, since
/// `backfill_lane_reports` would open the file again and fills a capped number of rows a pass. Lanes with no row at
/// all go first, then the newest.
/// Transcripts are taken while their sizes on disk fit `backfill_bytes` and fewer than `REPAIR_LANES_PER_PASS` are
/// rebuilt; the first is always taken.
#[allow(clippy::too_many_arguments)]
pub(super) fn rebuild_lost_rows(
    conn: &Connection,
    records: &[(Option<PathBuf>, Option<&OsStr>, &LaneRecord)],
    by_name: &HashMap<Option<&OsStr>, usize>,
    runs: &mut Vec<LaneRun>,
    ledgers: &mut HashMap<PathBuf, Vec<ChildEntry>>,
    reviewer_seat: &str,
    wait_log: Option<&Path>,
    playbook_of: fn(&str) -> Option<String>,
    backfill_bytes: u64,
    report_page_bytes: usize,
    report: &mut Report,
) -> anyhow::Result<()> {
    // The plain path is the one the archive keeps its rows under, when it holds the transcript at all.
    let mut statement = conn.prepare(
        "SELECT l.session_id, COALESCE(f.path, l.transcript), COALESCE(f.source, l.source), COALESCE(f.workspace, l.workspace) \
         FROM lane_runs l LEFT JOIN archived_file f ON f.path = substr(l.transcript, 1, length(l.transcript) - 4) \
         WHERE l.lane = 'session:' || l.session_id AND l.transcript LIKE '%.jsonl.zst' ORDER BY l.started_ms DESC, l.rowid",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let walked: HashSet<String> = runs.iter().map(|run| run.session_id.clone()).collect();
    let mut lost = Vec::new();
    for (session, transcript, source, workspace) in rows {
        if walked.contains(&session) {
            continue;
        }
        let path = PathBuf::from(transcript);
        let record = path.file_name().and_then(|name| by_name.get(&Some(plain_name(name)))).map(|&index| records[index].2);
        let mut named_lane: Option<String> = None;
        let has_row = match record {
            Some(record) => {
                let held: Option<String> = conn
                    .prepare_cached("SELECT session_id FROM lane_runs WHERE lane = ?1")?
                    .query_row(params![record.id], |row| row.get(0))
                    .optional()?;
                // A full row of another session is the lane's own: this one is not taken over it.
                if held.as_ref().is_some_and(|held| *held != stub_session(&record.id)) {
                    report.lane_repair.unrecorded += 1;
                    continue;
                }
                held.is_some()
            }
            // The record is gone: one named row on the plain path may still name the lane. Two would be two lanes.
            None => {
                named_lane = conn
                    .prepare_cached("SELECT MIN(lane) FROM lane_runs WHERE transcript = ?1 AND lane NOT LIKE 'session:%' HAVING COUNT(*) = 1")?
                    .query_row(params![plain_path(&path).to_string_lossy()], |row| row.get::<_, String>(0))
                    .optional()?;
                if named_lane.is_none() {
                    report.lane_repair.unrecorded += 1;
                    continue;
                }
                true
            }
        };
        lost.push((has_row, path, source, workspace, record, named_lane));
    }
    lost.sort_by_key(|(has_row, ..)| *has_row);
    let mut used = 0_u64;
    for (at, (_, path, source, workspace, record, named_lane)) in lost.iter().enumerate() {
        let Some(size) = resolve_transcript(path).and_then(|found| fs::metadata(found).ok()).map(|meta| meta.len()) else {
            report.lane_repair.unreadable.note(path);
            continue;
        };
        if report.lane_repair.rebuilt == REPAIR_LANES_PER_PASS || (used > 0 && used + size > backfill_bytes) {
            report.lane_repair.waiting = lost.len() - at;
            break;
        }
        let plain = plain_path(path);
        let dir = plain.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let siblings = ledgers.entry(dir.clone()).or_insert_with(|| read(&dir));
        let ledger = siblings.iter().find(|child| child.transcript.as_deref().and_then(Path::file_name) == plain.file_name());
        let children = read(&child_dir(path));
        let rebuilt = SessionManager::open_read_only_lenient(path).and_then(|manager| {
            let mut run = lane_run(&LaneInput {
                playbook_of,
                path,
                source,
                workspace: workspace.clone(),
                manager: &manager,
                record: *record,
                ledger,
                children: &children,
                reviewer_seat,
                wait_log,
            })?;
            if record.is_none() {
                keep_stored_identity(conn, &mut run)?;
            }
            if let Some(lane) = named_lane {
                keep_named_row(conn, &mut run, lane)?;
            }
            // What `backfill_lane_reports` stores. A running lane's report stays NULL, and one it would cut is left to it.
            if run.state.as_deref() != Some("running") {
                run.report = shown_report(&manager)
                    .ok()
                    .map(Option::unwrap_or_default)
                    .filter(|text| report_page_bytes == 0 || text.len() <= report_page_bytes);
            }
            Ok(run)
        });
        let Ok(run) = rebuilt else {
            report.lane_repair.unreadable.note(path);
            continue;
        };
        used += size;
        report.parsed.record(size);
        report.lanes_written += 1;
        report.lane_repair.rebuilt += 1;
        runs.push(run);
    }
    Ok(())
}

/// The `session_id` of a row built from its lane record alone.
fn stub_session(lane: &str) -> String {
    format!("lane:{lane}")
}

/// Deletes the review rows under the `session:<session id>` fallback name when `upsert_lane` re-keys that
/// `lane_runs` row to another name: the findings first, since `review_findings.run_id` has no cascade, then
/// the `review_runs` row. Without this a re-keyed review counts twice. Review rows under real lane names are
/// kept, so an earlier lane's reviews survive a revive.
fn delete_renamed_reviews(tx: &Transaction<'_>, run: &LaneRun) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM review_findings WHERE run_id IN (SELECT id FROM review_runs WHERE run_key IN (SELECT lane FROM lane_runs WHERE session_id = ?1 AND lane != ?2 AND lane = 'session:' || ?1))", params![run.session_id, run.lane])?;
    tx.execute("DELETE FROM review_runs WHERE run_key IN (SELECT lane FROM lane_runs WHERE session_id = ?1 AND lane != ?2 AND lane = 'session:' || ?1)", params![run.session_id, run.lane])?;
    Ok(())
}

/// Deletes the review rows an older build left behind under a `session:` name whose transcript now has a
/// `lane_runs` row under another name. A `session:` review run with no such lane row is kept: it may be the only
/// copy (an earlier issue). Findings first, as in `delete_renamed_reviews`.
pub(super) fn delete_left_behind_reviews(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let stale = "SELECT r.id FROM review_runs r WHERE r.run_key LIKE 'session:%' AND EXISTS (SELECT 1 FROM lane_runs l WHERE l.session_id = substr(r.run_key, 9) AND l.lane <> r.run_key)";
    tx.execute(&format!("DELETE FROM review_findings WHERE run_id IN ({stale})"), [])?;
    tx.execute(
        "DELETE FROM review_runs WHERE id IN (SELECT r.id FROM review_runs r WHERE r.run_key LIKE 'session:%' AND EXISTS (SELECT 1 FROM lane_runs l WHERE l.session_id = substr(r.run_key, 9) AND l.lane <> r.run_key))",
        [],
    )?;
    Ok(())
}

/// Writes a stub from a lane record: a missing lane is upserted whole, a current one (`outcome_rule` at
/// `OUTCOME_RULE`) is skipped, and a stale one takes only the outcome inputs the stub derived
/// (`accepted_yield`, `report_blocked`, `report_routine`, `ready_sha` and `ready_at_ms` where the stub has one,
/// `outcome_rule`) — a full stub upsert would overwrite every other column with stub defaults.
/// A stale row whose transcript is archived (`archived_file.path` names it, with or without `.zst`) is not
/// stamped: it stays below `OUTCOME_RULE` so `reset_unoutcomed` reparses its transcript. Only a
/// transcript-less stale row takes the stub's outcome. The bool is `upsert_lane`'s: only a newly
/// inserted lane counts as added; the update does not.
pub(super) fn upsert_stub(tx: &Transaction<'_>, stub: &LaneRun, now_ms: i64) -> rusqlite::Result<bool> {
    let stored: Option<i64> = tx.query_row("SELECT outcome_rule FROM lane_runs WHERE lane = ?1", params![stub.lane], |r| r.get(0)).optional()?;
    let Some(rule) = stored else { return upsert_lane(tx, stub, now_ms); };
    if rule >= OUTCOME_RULE { return Ok(false); }
    tx.execute(
        concat!("UPDATE lane_runs SET accepted_yield = ?1, report_blocked = ?2, report_routine = ?3, \
         ready_sha = COALESCE(?4, ready_sha), ready_at_ms = CASE WHEN ?4 IS NULL OR ", super::head_identity::same_commit!("?4", "ready_sha"), " THEN ready_at_ms END, ",
         keep_landing_for!("COALESCE(?4, ready_sha)"), " outcome_rule = ?5 WHERE lane = ?6 AND outcome_rule < ?5 \
         AND (lane_runs.transcript = '' OR NOT EXISTS (SELECT 1 FROM archived_file f WHERE f.path IN (lane_runs.transcript, \
         CASE WHEN lane_runs.transcript LIKE '%.zst' THEN substr(lane_runs.transcript, 1, length(lane_runs.transcript) - 4) \
         ELSE lane_runs.transcript || '.zst' END)))"),
        params![stub.accepted_yield, stub.report_blocked, stub.report_routine, stub.ready_sha, stub.outcome_rule, stub.lane],
    )?;
    Ok(false)
}

/// Writes, from a transcript read in place, only what the outcome rules read, into each stale row that names
/// `run.transcript`, with or without `.zst`. `report` is cleared so `backfill_lane_reports` refills it, as
/// `LANE_UPSERT` does.
pub(super) fn write_outcome_inputs(tx: &Transaction<'_>, run: &LaneRun) -> rusqlite::Result<usize> {
    let plain = run.transcript.strip_suffix(".zst").unwrap_or(&run.transcript);
    tx.execute(
        concat!("UPDATE lane_runs SET seat_write = ?1, report_routine = ?2, report_blocked = ?3, accepted_yield = ?4, \
         ready_at_ms = COALESCE(?6, CASE WHEN ", super::head_identity::same_commit!("ready_sha", "?5"), " THEN ready_at_ms END), \
         ", keep_landing_for!("?5"), "ready_sha = ?5, claimed_head = ?7, pr_url = ?8, report = NULL, outcome_rule = ?9 \
         WHERE transcript IN (?10, ?10 || '.zst') AND (outcome IS NULL OR outcome_rule <> ?9)"),
        params![run.seat_write, run.report_routine, run.report_blocked, run.accepted_yield, run.ready_sha, run.ready_at_ms,
            run.claimed_head, run.pr_url, run.outcome_rule, plain],
    )
}

/// Joins a record-less rebuild to the named row `lane`: what is left of the record, so its unit, BLOCKED report,
/// accepted yield and `completed` state (with its error) win over what the transcript shows.
fn keep_named_row(conn: &Connection, run: &mut LaneRun, lane: &str) -> rusqlite::Result<()> {
    let (unit, report_blocked, accepted_yield, outcome_rule, state, error) = conn
        .prepare_cached("SELECT unit, report_blocked, accepted_yield, outcome_rule, state, error FROM lane_runs WHERE lane = ?1")?
        .query_row(params![lane], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, i64>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, Option<String>>(5)?))
        })?;
    run.unit = unit.or(run.unit.take());
    run.report_blocked |= report_blocked;
    run.accepted_yield = match accepted_yield.as_deref() {
        Some("blocked") => Some("blocked"),
        // A `yielded` stored under a rule before 9 may have no yield call behind it: only a row derived under 9 keeps it.
        Some("yielded") if outcome_rule >= 9 => run.accepted_yield.or(Some("yielded")),
        Some("last-message") if outcome_rule >= 9 => run.accepted_yield.or(Some("last-message")),
        _ => run.accepted_yield,
    };
    if state.as_deref() == Some("completed") {
        run.state = state;
        run.error = error;
    }
    Ok(())
}

/// Fills what a record-less lane run lacks from the row its transcript already holds. A lane record names the
/// lane's label, branch, profile, head, ready sha, seat and write grant; a rebuild with no record would write
/// NULL over them. A `session:` fallback lane takes the stored lane id, so the upsert replaces that row. The
/// stored row names the transcript with or without `.zst`.
pub(super) fn keep_stored_identity(conn: &Connection, run: &mut LaneRun) -> rusqlite::Result<()> {
    let plain = run.transcript.strip_suffix(".zst").unwrap_or(&run.transcript);
    let stored = conn
        .query_row(
            "SELECT lane, seat, label, branch, profile, head, ready_sha, ready_at_ms, seat_write, claimed_head, parent, \
             depth, state, error, report_routine, pr_url, unit FROM lane_runs \
             WHERE transcript IN (?1, ?1 || '.zst') ORDER BY CASE WHEN lane LIKE 'session:%' THEN 1 ELSE 0 END LIMIT 1",
            params![plain],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, Option<String>>(5)?, r.get::<_, Option<String>>(6)?, r.get::<_, Option<i64>>(7)?, r.get::<_, bool>(8)?, r.get::<_, Option<String>>(9)?, r.get::<_, Option<String>>(10)?, r.get::<_, Option<i64>>(11)?, r.get::<_, Option<String>>(12)?, r.get::<_, Option<String>>(13)?, r.get::<_, bool>(14)?, r.get::<_, Option<String>>(15)?, r.get::<_, Option<String>>(16)?)),
        )
        .optional()?;
    let Some((lane, seat, label, branch, profile, head, ready_sha, ready_at_ms, seat_write, claimed_head, parent, depth, state, error, report_routine, pr_url, unit)) = stored else { return Ok(()); };
    if run.lane.starts_with("session:") { run.lane = lane; }
    if run.prs.is_empty() {
        run.prs = conn
            .prepare("SELECT repo, pr_number, url FROM lane_prs WHERE lane = ?1")?
            .query_map(params![run.lane], |row| Ok(PrLink { repo: row.get(0)?, number: row.get(1)?, url: row.get(2)? }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
    }
    run.pr_url = run.pr_url.take().or(pr_url);
    run.seat = if run.seat_from_header { seat.or(run.seat.take()) } else { run.seat.take().or(seat) };
    run.label = run.label.take().or(label);
    run.branch = run.branch.take().or(branch);
    run.profile = run.profile.take().or(profile);
    run.head = run.head.take().or(head);
    // The READY time belongs to the READY sha, so the pair is taken together and never mixed.
    if run.ready_sha.is_none() {
        run.ready_sha = ready_sha;
        run.ready_at_ms = ready_at_ms;
    }
    run.claimed_head = run.claimed_head.take().or(claimed_head);
    run.parent = run.parent.take().or(parent);
    run.depth = run.depth.or(depth);
    run.error = run.error.take().or(error);
    // A stored `running` is not inherited by a record-less run: the daemon no longer runs it, yet
    // this rebuild knows only that it does not know, so it stays `unknown`. Any other stored state
    // (failed, completed, cancelled, budget) still fills the gap.
    if matches!(run.state.as_deref(), None | Some("unknown"))
        && matches!(state.as_deref(), Some(s) if s != "running")
    {
        run.state = state;
    }
    run.seat_write |= seat_write;
    run.report_routine |= report_routine;
    // The stored unit wins over the derived one: a judge's unit is its writer's, not its own label.
    run.unit = run.unit.take().or(unit).or_else(|| unit_of(run.branch.as_deref(), run.label.as_deref()));
    Ok(())
}

/// The unit a lane works for: a `fix/<unit>` branch names it, else the lane's label.
fn unit_of(branch: Option<&str>, label: Option<&str>) -> Option<String> {
    branch.and_then(|b| b.strip_prefix("fix/")).or(label).map(str::to_owned)
}

/// What `lane_run` reads: a lane transcript, its place in the walk, and what names it.
pub(super) struct LaneInput<'a> {
    pub(super) path: &'a Path,
    pub(super) source: &'a str,
    pub(super) workspace: String,
    pub(super) manager: &'a SessionManager,
    /// The caller's record whose transcript path is this file.
    pub(super) record: Option<&'a LaneRecord>,
    /// The parent directory's ledger entry whose transcript is this file.
    pub(super) ledger: Option<&'a ChildEntry>,
    /// The lane's own children, from `<stem>/agents.jsonl`.
    pub(super) children: &'a [ChildEntry],
    /// The seat name `lanes.reviewSeat` configures, which a child counts as a reviewer.
    pub(super) reviewer_seat: &'a str,
    /// The wait.log the build-slot waits are read from (`wait_log_path`). `None` leaves those waits unknown.
    pub(super) wait_log: Option<&'a Path>,
    /// Reads a brief's playbook name from its first user text.
    pub(super) playbook_of: fn(&str) -> Option<String>,
}

/// The `lane_runs` row a lane transcript makes. The record's facts win over the ledger's, and both
/// win over what the transcript alone shows.
pub(super) fn lane_run(input: &LaneInput<'_>) -> anyhow::Result<LaneRun> {
    let manager = input.manager;
    let header = manager.header();
    let cows = manager.entries()?;
    let entries: Vec<&SessionEntry> = cows.iter().map(|entry| &**entry).collect();
    // A fork copies its source's entries and a parent journal carries its children's call entries;
    // both would double-count a run the child's own row already keeps. Inherited entries are the
    // file's first `inherited_event_count`, and a copied call names its child lane.
    let own = own_entries(&entries, header.inherited_event_count);
    let (record, ledger) = (input.record, input.ledger);
    let write = record.is_some_and(|record| record.write);

    let messages: Vec<&Message> = own
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message(message) => Some(&message.message),
            _ => None,
        })
        .collect();
    let calls: Vec<&Call> = own
        .iter()
        .filter_map(|entry| match entry {
            // The model counts keep every attempt, so a fallback's served model shows; only the
            // copied call entries of the lane's children are left out.
            SessionEntry::Call(call) if call.call.lane.is_none() => Some(&call.call),
            _ => None,
        })
        .collect();

    // The model counts keep every turn attempt, so a fallback's served model shows; they pass over side calls
    // (memory, compaction, advisor and any other purpose), as `unnamed_state` does, so a side call's model is not
    // counted as one that did the lane's work. The copied call entries of the lane's children are left out above.
    let mut by_model: BTreeMap<&str, u64> = BTreeMap::new();
    for call in calls.iter().filter(|call| call.purpose == Purpose::Turn) {
        let model = call.model_served.as_deref().unwrap_or(call.model_requested.as_str());
        *by_model.entry(model).or_default() += 1;
    }
    let mut ranked: Vec<(&str, u64)> = by_model.into_iter().collect();
    ranked.sort_by_key(|&(model, count)| (Reverse(count), model));
    let model = ranked.first().map(|(model, _)| (*model).to_owned());
    let models = (!ranked.is_empty()).then(|| {
        ranked
            .iter()
            .map(|(model, count)| format!("{model} {count}"))
            .collect::<Vec<_>>()
            .join(", ")
    });

    let mut seen = HashSet::new();
    let thinking: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::ThinkingLevelChange(change) => Some(change.thinking_level.as_str()),
            _ => None,
        })
        .filter(|level| seen.insert(*level))
        .collect();
    let thinking = (!thinking.is_empty()).then(|| thinking.join(", "));

    let total = |pick: fn(&Usage) -> Option<u64>| {
        clamp_i64(
            calls
                .iter()
                .map(|call| pick(&call.usage).unwrap_or(0))
                .sum::<u64>(),
        )
    };
    let model_time_ms = clamp_i64(
        calls
            .iter()
            .map(|call| call.timing.total_ms().unwrap_or(0))
            .sum::<u64>(),
    );
    let cost_nano = calls.iter().fold(0i64, |sum, call| {
        sum.saturating_add(call.cost.map_or(0, |cost| cost.0))
    });

    let tool_calls_by_id = calls_by_id(own);
    // A waited child's id resolves to its seat through the lane's own child ledger (`input.children`);
    // an id the ledger does not hold books as `other-child` in `tool_kinds`.
    let mut tool_time: BTreeMap<String, u64> = BTreeMap::new();
    let mut resolve_seat = |id: &str| -> Option<String> {
        input
            .children
            .iter()
            .find(|child| child.id == id)
            .map(|child| child.seat.clone())
    };
    for entry in own {
        let SessionEntry::Message(entry) = entry else {
            continue;
        };
        let Message::ToolResult(result) = &entry.message else {
            continue;
        };
        let call = tool_calls_by_id.get(result.tool_call_id.as_str()).copied();
        let duration = result.duration_ms.unwrap_or(0);
        let kinds = tool_kinds(&result.tool_name, call, &mut resolve_seat);
        // A task wait's duration books in equal shares across the waited children, one share per
        // key `tool_kinds` returns; the last key takes the remainder, so no millisecond is lost to
        // the split. One key takes the whole duration.
        let share = duration / kinds.len() as u64;
        let last = kinds.len() - 1;
        for (index, kind) in kinds.into_iter().enumerate() {
            let booked = if index == last {
                duration - share * last as u64
            } else {
                share
            };
            *tool_time.entry(kind).or_default() += booked;
        }
    }
    // `split-version`=1 marks a map booked by the split classifier above; a map without the key was
    // booked by the old plain-`other` classifier. Its 1ms counts in `tool_time_ms`, the sum of the
    // map, and readers that sum the map's values see it too.
    tool_time.insert("split-version".to_owned(), 1);
    let tool_time_ms = clamp_i64(tool_time.values().sum::<u64>());
    let tool_rows = tool_call_rows(own, header.inherited_event_count.unwrap_or(0))?;
    let tool_calls = i64::try_from(tool_rows.len())?;

    let wall_ms = match (own.last(), parsed_ms(&header.timestamp)) {
        (Some(last), Some(start)) => parsed_ms(last.timestamp()).map(|end| end - start),
        _ => None,
    };

    let (mut planner, mut reviewer, mut other) = (0, 0, 0);
    let mut states: BTreeMap<String, u64> = BTreeMap::new();
    for child in input.children {
        if child.seat.contains("planner") {
            planner += 1;
        } else if child.seat == input.reviewer_seat {
            reviewer += 1;
        } else {
            other += 1;
        }
        *states
            .entry(format!("{}/{}", child.seat, child.status))
            .or_default() += 1;
    }

    let mut violations: BTreeMap<String, u64> = BTreeMap::new();
    for message in &messages {
        let content = match message {
            Message::User(user) => &user.content,
            Message::Custom(custom) if custom.custom_type == frank_types::RULE_INTERRUPT_TYPE => {
                &custom.content
            }
            _ => continue,
        };
        for rule in violated_rules(&user_text(content)) {
            *violations.entry(rule).or_default() += 1;
        }
    }

    let lane = record
        .map(|record| record.id.clone())
        .or_else(|| ledger.and_then(|child| child.lane.clone()))
        .unwrap_or_else(|| format!("session:{}", header.id));
    let state = record
        .and_then(|record| record.state.clone())
        .or_else(|| ledger.map(|child| child.status.clone()));
    let error = record
        .and_then(|record| record.error.clone())
        .or_else(|| ledger.and_then(|child| child.error.clone()));
    let (state, error) = match state {
        Some(state) => (Some(state), error),
        None => unnamed_state(&calls, &messages),
    };

    // The store's `report` column is a copy this pass backfills after the derivation, so it can hold the
    // report's first line alone; `shown_report` is the one reader of the report a lane delivered, and the
    // derivation reads it here so the two cannot disagree.
    let shown = frank_session::session::lane_report::shown_report(input.manager).ok().flatten();
    let text = shown.clone()
        .or_else(|| record.and_then(|record| record.report.clone()))
        .or_else(|| {
            messages.iter().rev().find_map(|message| match message {
                Message::Assistant(reply) => Some(assistant_text(reply)),
                _ => None,
            })
        })
        .unwrap_or_default();
    let first_user = first_user_text(own);
    let branch = record.and_then(|record| record.branch.clone());
    let unit = unit_of(branch.as_deref(), record.and_then(|record| record.label.as_deref()));

    // The seat may write when its lane record grants it or its header names an edit or write tool, the same
    // test spawn applies (tools/task/spawn.rs).
    let seat_write = write
        || header
            .child_composition
            .as_ref()
            .is_some_and(|composition| {
                composition.tools.iter().any(|tool| {
                    tool == frank_tool_api::names::EDIT.as_str()
                        || tool == frank_tool_api::names::WRITE.as_str()
                })
            });
    let classified = classification_line(&text);
    let word = classified.as_ref().map(|(word, _, _)| word.as_str());
    // A lane that yielded nothing to deliver (no code change, or the work already on trunk) is read-only.
    let report_routine = matches!(word, Some("ROUTINE" | "SUPERSEDED"));
    let report_blocked = word == Some("BLOCKED");
    let error = match (error, &classified) {
        (None, Some((_, _, line))) if report_blocked => blocked_reason(line),
        (error, _) => error,
    };
    let claims_ready = word == Some("READY");
    let pr_url = PR_URL.find(&text).map(|found| found.as_str().to_owned());
    let ready_sha = classified
        .as_ref()
        .and_then(|(_, sha, _)| sha.as_deref())
        .filter(|_| write)
        .map(str::to_ascii_lowercase);
    let ready_at_ms = ready_sha.as_deref().and_then(|sha| ready_at_ms(own, sha));
    // The lane's own commit: a write lane's head the row kept, else the `HEAD <sha>` line its report names.
    // A lane with no write grant has none.
    let head = if write {
        record.and_then(|record| record.head.clone()).or_else(|| {
            REPORT_HEAD
                .captures(&text)
                .map(|found| found[1].to_ascii_lowercase())
        })
    } else {
        None
    };
    // The commit a lane claims it delivered: its READY sha, else its head when the report opens READY. A lane
    // that made no commit keeps its worktree's base as its head, and every later head of its parent contains
    // that base, so a lane with no READY claim has no claimed head.
    let claimed_head = if claims_ready {
        ready_sha.clone().or_else(|| head.clone())
    } else {
        None
    };

    let named_seat = record
        .and_then(|record| record.seat.clone())
        .or_else(|| ledger.map(|child| child.seat.clone()));
    let seat_from_header = named_seat.is_none();
    let waits = lane_waits(own, &header.timestamp, branch.as_deref(), input.wait_log);
    let started_ms = parsed_ms(&header.timestamp);
    let parent = record
        .and_then(|record| record.parent.clone())
        .or_else(|| header.parent_session.clone());
    let target_repo = repo_of_brief(&first_user, parent.is_some());
    Ok(LaneRun {
        lane,
        session_id: header.id.clone(),
        transcript: input.path.to_string_lossy().into_owned(),
        source: input.source.to_owned(),
        workspace: input.workspace.clone(),
        label: record.and_then(|record| record.label.clone()),
        profile: record
            .and_then(|record| record.profile.clone())
            .or_else(|| applied_profile(own))
            .filter(|name| name != DEFAULT_PROFILE),
        tool_rows,
        parent,
        depth: record.and_then(|record| record.depth).map(i64::from),
        seat: named_seat.or_else(|| {
            header
                .child_composition
                .as_ref()
                .and_then(|composition| composition.seat.clone())
        }),
        seat_from_header,
        deliverable_kind: DeliverableKind::from_brief(&first_user).map(DeliverableKind::as_str),
        target_repo,
        playbook: recorded_playbook(input.playbook_of, &first_user),
        unit,
        branch,
        model,
        model_calls: clamp_i64(
            // The sends themselves; the model counts keep every attempt, so a fallback shows.
            calls.iter().filter(|call| call.attempt == 0).count(),
        ),
        models,
        thinking,
        planner_children: planner,
        reviewer_children: reviewer,
        other_children: other,
        child_states: serde_json::json!(states).to_string(),
        tool_calls,
        tool_time_ms,
        tool_time: serde_json::json!(tool_time).to_string(),
        model_time_ms,
        wall_ms,
        input_tokens: total(|usage| usage.input),
        output_tokens: total(|usage| usage.output),
        cached_tokens: total(|usage| usage.cache_read),
        total_tokens: total(|usage| usage.total_tokens),
        cost_nano,
        rule_violations: serde_json::json!(violations).to_string(),
        state,
        error,
        // A READY line may name the sha in upper case; the landing log and git print lower case. Only
        // a lane with a write grant makes a landing claim, the same decision the yield gate makes.
        ready_sha,
        ready_at_ms,
        issue: issue_of_brief(&first_user),
        ask: ask_of_brief(&first_user),
        ask_checked: true,
        started_ms,
        // Queued-at: the instant the spawner decided this lane should run, stamped at
        // the launch site and carried in the transcript header. A lane spawned with no
        // queue (revive, backfill) carries no value and gets queued_at_ms = started_ms,
        // so its wait reads 0 rather than unknown.
        queued_at_ms: queued_or_started(header, started_ms),
        cost_source: cost_source_of(&calls),
        build_sha: header
            .child_composition
            .as_ref()
            .and_then(|composition| composition.build_sha.clone()),
        seat_text_sha: header
            .child_composition
            .as_ref()
            .and_then(|composition| composition.role_sha256.clone()),
        head,
        claimed_head,
        outcome_rule: OUTCOME_RULE,
        seat_write,
        report_routine,
        report_blocked,
        accepted_yield: super::yield_evidence::accepted_yield_in(own.iter().copied(), shown.as_deref()),
        pr_url,
        waits,
        report: None,
        prs: pr_links(&text),
    })
}

/// Each distinct `https://github.com/<owner>/<repo>/pull/<n>` url in `text`, in url order.
fn pr_links(text: &str) -> Vec<PrLink> {
    let mut links: BTreeMap<String, PrLink> = BTreeMap::new();
    for found in PR_URL.captures_iter(text) {
        let (Some(url), Some(repo), Some(number)) = (found.get(0), found.get(1), found.get(2))
        else {
            continue;
        };
        let Ok(number) = number.as_str().parse::<i64>() else {
            continue;
        };
        links
            .entry(url.as_str().to_owned())
            .or_insert_with(|| PrLink {
                repo: repo.as_str().to_owned(),
                number,
                url: url.as_str().to_owned(),
            });
    }
    links.into_values().collect()
}

/// The line a report is classified by, with the landing sha it claims: the first line whose opening word
/// is `READY`, `BLOCKED`, `ROUTINE` or `SUPERSEDED`. A lane writes its playbook line first
/// (`rules/playbook-line-first`), so the word that says how the lane ended is rarely on the first line.
/// `None` when no line opens with one of them.
pub(super) fn classification_line(text: &str) -> Option<(String, Option<String>, &str)> {
    text.lines().find_map(|line| {
        let trimmed = line.trim_start();
        let opener = trimmed.strip_prefix("**").unwrap_or(trimmed);
        let line = opener.trim_start_matches(['#', '>']).trim_start();
        let word = crate::claim_check::opener_word(line.split_whitespace().next()?);
        ["READY", "BLOCKED", "ROUTINE", "SUPERSEDED"]
            .into_iter()
            .find(|key| word.eq_ignore_ascii_case(key))
            .map(|key| (key.to_owned(), crate::claim_check::landing_sha(line), line))
    })
}

/// The landing sha a report claims, from its classification line: lower-cased, and only for a lane with
/// a write grant (a read-only seat's READY names another run's commit). `None` when it names none.
pub(super) fn ready_sha_of_report(report: &str, write: bool) -> Option<String> {
    classification_line(report)
        .and_then(|(_, sha, _)| sha)
        .filter(|_| write)
        .map(|sha| sha.to_ascii_lowercase())
}

/// The time a lane first reported READY for `sha`: the instant of the oldest own assistant reply whose report
/// (its yield report, else its text) or whose text opens with a landing sha naming `sha`. A reply a refused yield
/// or a rule-cut interrupt follows is superseded and skipped, since `lane_report` does not count it as the lane's
/// report. When every such reply is superseded, the oldest one's time stands, as `shown_report` falls back to a
/// refused reply too. `None` when no reply names `sha` or its entry has no RFC 3339 timestamp.
pub(super) fn ready_at_ms(own: &[&SessionEntry], sha: &str) -> Option<i64> {
    let mut first = None;
    for (at, entry) in own.iter().enumerate() {
        let SessionEntry::Message(message) = entry else { continue };
        let Message::Assistant(reply) = &message.message else { continue };
        if !names_ready(entry, reply, sha) {
            continue;
        }
        let time = parsed_ms(entry.timestamp());
        if !superseded(&own[at + 1..]) {
            return time;
        }
        first.get_or_insert(time);
    }
    first.flatten()
}

/// Whether an assistant reply's report (its yield report, else its text) or its text opens with a landing sha
/// naming `sha`.
fn names_ready(entry: &SessionEntry, reply: &AssistantMessage, sha: &str) -> bool {
    let text = assistant_text(reply);
    let report = frank_session::session::lane_report::report_in(&[Cow::Borrowed(entry)]).unwrap_or_default();
    [report.as_str(), text.as_str()].into_iter().any(|text| {
        classification_line(text)
            .and_then(|(_, found, _)| found)
            .is_some_and(|found| super::head_identity::names_same_commit(&found, sha))
    })
}

/// Whether a reply is superseded: a refused `yield` or a rule-cut interrupt sits among the messages after it,
/// before the next assistant reply.
fn superseded(after: &[&SessionEntry]) -> bool {
    after
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message(message) => Some(&message.message),
            _ => None,
        })
        .take_while(|message| !matches!(message, Message::Assistant(_)))
        .any(|message| match message {
            Message::ToolResult(result) => {
                result.is_error && result.tool_name == frank_tool_api::names::YIELD.as_str()
            }
            Message::Custom(custom) => {
                custom.custom_type == frank_types::RULE_INTERRUPT_TYPE
                    && !violated_rules(&user_text(&custom.content)).is_empty()
            }
            _ => false,
        })
}

/// The reason a BLOCKED report gives: the text after its opening word, on its classification line.
fn blocked_reason(line: &str) -> Option<String> {
    let first = line.trim_start();
    let reason = first.get(..7).filter(|w| w.eq_ignore_ascii_case("BLOCKED")).map_or("", |_| &first[7..]).trim_start_matches([':', ' ']).trim();
    (!reason.is_empty()).then(|| reason.to_owned())
}

/// The state of a lane nothing names: `failed`, with the error class of its last call, when that call
/// errored; otherwise `unknown`. Only the run's own turn calls decide: every other purpose is a call
/// beside the run and is passed over, unless compaction is what ended it: a compaction failed after the
/// last turn call and the last reply is the failed overflow recovery, whose text then is the error.
fn unnamed_state(calls: &[&Call], messages: &[&Message]) -> (Option<String>, Option<String>) {
    let side = |call: &&&Call| call.purpose != Purpose::Turn;
    let compaction_failed = calls.iter().rev().take_while(side).any(|call| call.purpose == Purpose::Compaction && call.outcome == Outcome::Error);
    let last_reply = messages.iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply),
        _ => None,
    });
    let reply_error = last_reply.and_then(|reply| reply.error_message.as_deref());
    // The opening words of `RECOVERY_FAILED` in frank-runtime's runtime/chat.rs.
    if let Some(error) = reply_error.filter(|error| compaction_failed && error.starts_with("Context overflow recovery failed")) {
        return (Some("failed".to_owned()), Some(format!("compaction failed: {error}")));
    }
    match calls.iter().rev().find(|call| !side(call)) {
        Some(call) if call.outcome == Outcome::Error => (
            Some("failed".to_owned()),
            call.error_class
                .and_then(|class| serde_json::to_value(class).ok())
                .and_then(|value| value.as_str().map(str::to_owned)),
        ),
        _ => (Some("unknown".to_owned()), None),
    }
}

/// Each `rule` named by a `reason="rule_violation"` tag in `text`.
fn violated_rules(text: &str) -> Vec<String> {
    text.match_indices(RULE_VIOLATION)
        .filter_map(|(at, _)| {
            let open = text[..at].rfind('<').unwrap_or(0);
            let close = text[at..].find('>').map_or(text.len(), |end| at + end);
            let (_, rest) = text[open..close].split_once("rule=\"")?;
            rest.split('"').next().map(str::to_owned)
        })
        .collect()
}

fn user_text(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => text.clone(),
        UserMessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                UserContent::Text(text) => Some(text.text.as_str()),
                UserContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

fn assistant_text(reply: &AssistantMessage) -> String {
    reply
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `timestamp` as Unix milliseconds, or `None` when it is not RFC 3339.
pub(super) fn parsed_ms(timestamp: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|time| time.timestamp_millis())
}

/// The instant a lane was queued, falling back to the instant it started.
///
/// A lane spawned with no queue (a revive, a wake, a CLI lane start, a backfill) carries
/// no stamp in its header, and its wait must read 0 rather than unknown. Measuring that
/// needs no second clock read: the start instant is already `started_ms`.
fn queued_or_started(header: &SessionHeader, started_ms: Option<i64>) -> Option<i64> {
    header.queued_at_ms.or(started_ms)
}

/// The entries after a fork's inherited prefix: a fork copies its source's entries first.
pub(super) fn own_entries<'b, 'a>(
    entries: &'b [&'a SessionEntry],
    inherited: Option<usize>,
) -> &'b [&'a SessionEntry] {
    entries.get(inherited.unwrap_or(0)..).unwrap_or(&[])
}

/// The profile a run with no setup chosen runs under. The archive's `profile` column never names it.
pub(super) const DEFAULT_PROFILE: &str = "default";

/// The profile the last `profile_applied` entry in `own` names. `profile_applied` is an unknown entry to this
/// build; its fields are read as `ProfileRecord`.
fn applied_profile(own: &[&SessionEntry]) -> Option<String> {
    let last = own.iter().rev().find_map(|entry| match entry {
        SessionEntry::Unknown(entry) if entry.kind == "profile_applied" => Some(entry),
        _ => None,
    })?;
    let record: frank_session::session::ProfileRecord =
        serde_json::from_value(serde_json::Value::Object(last.rest.clone().into_iter().collect())).ok()?;
    Some(record.name)
}

/// The text of the first user message in `own`, or empty when there is none.
pub(super) fn first_user_text(own: &[&SessionEntry]) -> String {
    own.iter()
        .find_map(|entry| match entry {
            SessionEntry::Message(message) => match &message.message {
                Message::User(user) => Some(user_text(&user.content)),
                _ => None,
            },
            _ => None,
        })
        .unwrap_or_default()
}

/// The first user text of the transcript at `path`, read as `backfill_lane_facts` reads it; `None` when the
/// file cannot be read.
pub(super) fn brief_of_transcript(path: &Path) -> Option<String> {
    let manager = SessionManager::open_read_only_lenient(path).ok()?;
    let cows = manager.entries().ok()?;
    let entries: Vec<&SessionEntry> = cows.iter().map(|entry| &**entry).collect();
    Some(first_user_text(own_entries(&entries, manager.header().inherited_event_count)))
}

/// The repository the spawner's line names: the last `repo:` line directly under a `deliverable:` line,
/// which is how `brief_lines` writes the pair. A lane with no parent is a `task` lane of a root or headless
/// chat or one `frank lane spawn` started, so there the pair counts only where it ends the brief, not in a
/// pasted one. A parented brief with no `deliverable:` line has the older shape, whose last `repo:` line is
/// the spawner's.
fn repo_of_brief(brief: &str, has_parent: bool) -> Option<String> {
    let (mut paired, mut last, mut deliverable, mut under_deliverable) = (None, None, false, false);
    let mut lines = brief.lines();
    while let Some(line) = lines.next() {
        if let Some(repo) = line.strip_prefix("repo:") {
            last = Some(repo);
            if under_deliverable {
                paired = Some((repo, lines.clone()));
            }
        }
        under_deliverable = line.starts_with("deliverable:");
        deliverable |= under_deliverable;
    }
    let repo = match paired {
        Some((repo, rest)) if has_parent || ends_brief(rest.clone()) => Some(repo),
        _ => last.filter(|_| has_parent && !deliverable),
    }?
    .trim();
    (!repo.is_empty()).then(|| repo.to_owned())
}

/// Whether `rest` holds only what follows the goal in a lane's first message: the paragraphs the spawner
/// and the brief template add, then nothing or a heading. Any other text means the goal went on.
fn ends_brief<'a>(rest: impl Iterator<Item = &'a str>) -> bool {
    const ADDED: [&str; 6] = [
        "delegable:",
        "width:",
        "reviewers:",
        "panel for ",
        "Checkout note:",
        "Planner:",
    ];
    let mut added = false;
    for line in rest {
        if line.starts_with("# ") {
            return true;
        }
        if line.trim().is_empty() {
            added = false;
        } else if ADDED.iter().any(|start| line.starts_with(start)) {
            added = true;
        } else if !added {
            return false;
        }
    }
    true
}

/// The `cost_source` wire word of a lane's calls: `unknown` with no calls, the one word they all
/// share, else `mixed`.
fn cost_source_of(calls: &[&Call]) -> String {
    let mut sources = calls.iter().map(|call| call.cost_source);
    let Some(first) = sources.next() else {
        return "unknown".to_owned();
    };
    if sources.any(|source| source != first) {
        return "mixed".to_owned();
    }
    serde_json::to_value(first)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The playbook a lane row records: the brief's name in the one spelling the daemon's lane row
/// uses (`playbook_name`, crates/frank-daemon/src/lanes/runtime.rs:814), a trailing `.md`
/// removed, and no value when the brief names `none`, the token a brief uses for no playbook.
/// The loader's other token, `n/a`, is not tested here: `playbook_of` keeps the token's last
/// `/`- or `:`-separated segment, so `n/a` reaches this function as `a`.
fn recorded_playbook(playbook_of: fn(&str) -> Option<String>, brief: &str) -> Option<String> {
    let named = (playbook_of)(brief)?;
    let name = named.strip_suffix(".md").unwrap_or(&named);
    (!name.is_empty() && !name.eq_ignore_ascii_case("none")).then(|| name.to_owned())
}

/// Sets `issue`, `ask`, `started_ms`, `queued_at_ms`, `cost_source` and `playbook` from the transcript on
/// every lane row not yet started-stamped, on every row whose playbook is a stale label: one that ends in `.`
/// or holds `<`, the text a brief's `playbook:` line left before `playbook_of` trimmed it, and on every row
/// whose `ask_checked` is 0. The derived name fits neither test, so a row is re-derived once. The
/// update that writes `ask` also sets `ask_checked`. A transcript that cannot be read
/// keeps its values and is tried again on the next pass; one moved to a far copy keeps its values and is
/// not opened until its file is fetched back. Transcripts are taken in lane order while their
/// sizes fit `backfill_bytes`; the first is always taken. Each one read is charged to `report.parsed`.
/// Then names each unnamed lane's seat from its transcript header (`fill_header_seats`).
/// Returns the rows whose issue is known.
pub fn backfill_lane_facts(
    conn: &Connection,
    playbook_of: fn(&str) -> Option<String>,
    backfill_bytes: u64,
    report: &mut Report,
) -> anyhow::Result<usize> {
    let mut select = conn.prepare(
        "SELECT lane, transcript FROM lane_runs \
         WHERE started_ms IS NULL OR playbook LIKE '%.' OR instr(playbook, '<') > 0 OR ask_checked = 0 ORDER BY lane",
    )?;
    let pending = select
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(select);
    let mut facts = Vec::new();
    let mut used = 0_u64;
    for (lane, transcript) in pending {
        // A moved transcript has no local file: the row keeps its values until the file is fetched back.
        if frank_session::session::transcript_offload::refuse_moved(Path::new(&transcript)).is_err() {
            continue;
        }
        let size = fs::metadata(&transcript).map_or(0, |meta| meta.len());
        if used > 0 && used + size > backfill_bytes {
            break;
        }
        let Ok(manager) = SessionManager::open_read_only_lenient(Path::new(&transcript)) else {
            continue;
        };
        let Ok(cows) = manager.entries() else {
            continue;
        };
        used += size;
        report.parsed.record(size);
        let header = manager.header();
        let entries: Vec<&SessionEntry> = cows.iter().map(|entry| &**entry).collect();
        let own = own_entries(&entries, header.inherited_event_count);
        let first_user = first_user_text(own);
        let issue = issue_of_brief(&first_user);
        let ask = ask_of_brief(&first_user);
        let calls: Vec<&Call> = own
            .iter()
            .filter_map(|entry| match entry {
                SessionEntry::Call(call) if call.call.lane.is_none() => Some(&call.call),
                _ => None,
            })
            .collect();
        let started_ms = parsed_ms(&header.timestamp);
        facts.push((
            lane,
            issue,
            ask,
            started_ms,
            queued_or_started(header, started_ms),
            cost_source_of(&calls),
            recorded_playbook(playbook_of, &first_user),
        ));
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut numbered = 0;
    for (lane, issue, ask, started_ms, queued_at_ms, cost_source, playbook) in &facts {
        tx.execute(
            "UPDATE lane_runs SET issue = ?1, ask = ?2, ask_checked = 1, started_ms = ?3, queued_at_ms = ?4, \
             cost_source = ?5, playbook = ?6 WHERE lane = ?7",
            params![issue, ask, started_ms, queued_at_ms, cost_source, playbook, lane],
        )?;
        if issue.is_some() {
            numbered += 1;
        }
    }
    tx.commit()?;
    super::lane_facts::fill_header_seats(conn)?;
    Ok(numbered)
}

pub(super) fn lane_run_from_record(r: &LaneRecord, parent: Option<String>) -> LaneRun {
    // A row built without its transcript classifies the report the record carries, as the parsed path does.
    let classified = classification_line(r.report.as_deref().unwrap_or_default());
    let word = classified.as_ref().map(|(word, _, _)| word.as_str());
    let report_routine = matches!(word, Some("ROUTINE" | "SUPERSEDED"));
    let report_blocked = word == Some("BLOCKED");
    let error = match (r.error.clone(), &classified) {
        (None, Some((_, _, line))) if report_blocked => blocked_reason(line),
        (error, _) => error,
    };
    let ready_sha = classified
        .as_ref()
        .and_then(|(_, sha, _)| sha.as_deref())
        .filter(|_| r.write)
        .map(str::to_ascii_lowercase);
    let claimed_head = if word == Some("READY") {
        ready_sha.clone().or_else(|| r.head.clone().filter(|_| r.write))
    } else {
        None
    };
    LaneRun {
        lane: r.id.clone(),
        session_id: stub_session(&r.id),
        transcript: r.transcript.clone().unwrap_or_default(),
        source: FRANK_SOURCE.to_owned(),
        label: r.label.clone(),
        parent,
        depth: r.depth.map(i64::from),
        seat: r.seat.clone(),
        unit: unit_of(r.branch.as_deref(), r.label.as_deref()),
        branch: r.branch.clone(),
        child_states: "{}".to_owned(),
        tool_time: "{}".to_owned(),
        rule_violations: "{}".to_owned(),
        state: r.state.clone(),
        error,
        cost_source: "none".to_owned(),
        profile: r.profile.clone(),
        head: r.head.clone(),
        seat_write: r.write,
        ready_sha,
        claimed_head,
        report_routine,
        report_blocked,
        accepted_yield: super::yield_evidence::accepted_yield_of_report(r.report.as_deref()),
        outcome_rule: OUTCOME_RULE,
        ask_checked: false,
        ..Default::default()
    }
}

/// `n` as an `i64`, clamped to `i64::MAX`.
fn clamp_i64(n: impl TryInto<i64>) -> i64 { n.try_into().unwrap_or(i64::MAX) }
