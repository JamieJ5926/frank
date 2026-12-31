//! One row of labels per finished job on `lane_results`, so a question about models, cost, reviews or
//! failures is one query. The daemon writes the row as the job ends (`label_ended_job`) and the archive pass
//! writes it again when a lane under the job or the job's landing or failure changed (`label_changed_jobs`).
//! Both end in `label_job`, so the two cannot disagree.
//!
//! A job is a finished lane that made a model call and has no parent lane, or whose parent is a lead. Every
//! other lane is a helper: it is counted on its job's row and has none of its own. A value comes only from what
//! the sessions, the reviews and git show, never from a role's setting. What they do not show is NULL, and
//! `reason` says why.
//!
//! `tools/lane-success.py` owns the other columns of the table (what became of the work after it landed). A row
//! written here first leaves its `checked_ms` empty, which its fill reads as a landing not yet checked.

use super::lane_run::{first_user_text, own_entries};
use super::lane_tags::{repo_name, slug};
use super::review::synthesize_lane_run;
use super::*;
use crate::claim_check::{WrittenPaths, is_abbrev_hex_sha};
use frank_session::session::lane_report::verdict_of_recorded;
use frank_tool_api::names;
use regex::Regex;
use rusqlite::types::Value;
use std::sync::LazyLock;

/// The label columns `open` adds to `lane_results`, all NULL on a row this module has not written.
pub(super) const COLUMNS: [(&str, &str, &str); 52] = [
    ("lane_results", "project", "TEXT"),
    ("lane_results", "role", "TEXT"),
    ("lane_results", "playbook", "TEXT"),
    ("lane_results", "kind", "TEXT"),
    ("lane_results", "parent_lead", "TEXT"),
    ("lane_results", "experiment", "TEXT"),
    ("lane_results", "arm", "TEXT"),
    ("lane_results", "diagnosis_lane", "TEXT"),
    ("lane_results", "owner_model", "TEXT"),
    ("lane_results", "owner_level", "TEXT"),
    ("lane_results", "owner_edited", "TEXT"),
    ("lane_results", "writer_mode", "TEXT"),
    ("lane_results", "writer_model", "TEXT"),
    ("lane_results", "writer_level", "TEXT"),
    ("lane_results", "helper_writer_model", "TEXT"),
    ("lane_results", "writers", "TEXT"),
    ("lane_results", "reviewer_model", "TEXT"),
    ("lane_results", "reviewer_level", "TEXT"),
    ("lane_results", "review_head", "TEXT"),
    ("lane_results", "review_range", "TEXT"),
    ("lane_results", "first_verdict", "TEXT"),
    ("lane_results", "rounds_to_pass", "INTEGER"),
    ("lane_results", "review_findings", "TEXT"),
    ("lane_results", "review_files", "INTEGER"),
    ("lane_results", "review_added", "INTEGER"),
    ("lane_results", "review_removed", "INTEGER"),
    ("lane_results", "size_basis", "TEXT"),
    ("lane_results", "size_band", "TEXT"),
    ("lane_results", "handed_head", "TEXT"),
    ("lane_results", "handed_files", "INTEGER"),
    ("lane_results", "handed_added", "INTEGER"),
    ("lane_results", "handed_removed", "INTEGER"),
    ("lane_results", "own_tokens", "INTEGER"),
    ("lane_results", "tree_tokens", "INTEGER"),
    ("lane_results", "own_cost_nano", "INTEGER"),
    ("lane_results", "tree_cost_nano", "INTEGER"),
    ("lane_results", "own_unpriced_calls", "INTEGER"),
    ("lane_results", "tree_unpriced_calls", "INTEGER"),
    ("lane_results", "wall_min", "REAL"),
    ("lane_results", "model_min", "REAL"),
    ("lane_results", "tool_min", "REAL"),
    ("lane_results", "helper_counts", "TEXT"),
    ("lane_results", "agents_running_at_start", "INTEGER"),
    ("lane_results", "build_sha", "TEXT"),
    ("lane_results", "seat_text_sha", "TEXT"),
    ("lane_results", "landed", "INTEGER"),
    ("lane_results", "landed_sha", "TEXT"),
    ("lane_results", "first_main_ms", "INTEGER"),
    ("lane_results", "failure_class", "TEXT"),
    ("lane_results", "failure_cause", "TEXT"),
    ("lane_results", "outside", "INTEGER"),
    // Empty when nothing is missing, so a row that has labels never has NULL here.
    ("lane_results", "reason", "TEXT"),
];

/// Seats whose children are jobs of their own, beside any lane on the `LEAD_PLAYBOOK`.
const LEAD_SEATS: [&str; 2] = ["lead", "rebaser"];
const LEAD_PLAYBOOK: &str = "orchestrate";

/// Whether a lane row with this seat and playbook is a lead: its children are jobs of their own.
pub fn is_lead(seat: Option<&str>, playbook: Option<&str>) -> bool {
    playbook == Some(LEAD_PLAYBOOK) || seat.is_some_and(|seat| LEAD_SEATS.contains(&seat))
}

/// Seats that write a project's files.
const WRITING_SEATS: [&str; 18] = [
    "implementer", "implementer-ds", "poteto-agent", "poteto-agent-deep", "pot", "frank", "frank-deep", "unit", "unit-agent",
    "worker", "task", "bug-fixer", "feature-builder", "perf-engineer", "perf-engineer-ds", "refactorer", "mechanical", "rebaser",
];

const DIAGNOSE_SEAT: &str = "diagnose";

/// The kind of work a playbook names; it wins over the seat's.
const PLAYBOOK_KINDS: [(&str, &str); 23] = [
    ("bug-fix", "bug fix"),
    ("feature", "feature"),
    ("perf-issue", "speed"),
    ("refactoring", "clean-up"),
    ("research", "research"),
    ("investigation", "research"),
    ("diagnose", "research"),
    ("eval", "research"),
    ("landing", "landing"),
    ("verify", "review"),
    ("review", "review"),
    ("pr-babysitter", "other"),
    ("orchestrate", "other"),
    ("multi-phase-plan", "other"),
    ("rebase-branch", "other"),
    ("rebase", "other"),
    ("hillclimb", "other"),
    ("prototype", "other"),
    ("runtime-forensics", "other"),
    ("autonomous-run", "other"),
    ("visual-parity", "other"),
    ("authoring-a-skill", "other"),
    ("pr-factory", "other"),
];

const SEAT_KINDS: [(&str, &str); 15] = [
    ("bug-fixer", "bug fix"),
    ("feature-builder", "feature"),
    ("rebaser", "landing"),
    ("lander", "landing"),
    ("reviewer", "review"),
    ("verifier", "review"),
    ("analyst", "research"),
    ("researcher", "research"),
    ("diagnose", "research"),
    ("explorer", "research"),
    ("evaluator", "research"),
    ("docs-keeper", "docs"),
    ("perf-engineer", "speed"),
    ("perf-engineer-ds", "speed"),
    ("refactorer", "clean-up"),
];

/// The rules `tools/lane-success.py` classes a failure by. A `cause` row names the cause of its class.
const FAILURE_RULES: &str = include_str!("../../../../tools/failure-causes.tsv");
/// What those rules say of a class with no `cause` row.
const UNKNOWN_CAUSE: &str = "unknown";

/// Failure causes that are not the model's work, and those that are.
const OUTSIDE_CAUSES: [&str; 5] = ["account-or-machine", "machinery", "instructions", "stopped", "needs the user's decision"];
const OWN_CAUSES: [&str; 3] = ["model", "no-code", "already-fixed"];

/// Several different values where one was asked for.
const MIXED: &str = "mixed";

/// Reviewers started within this of a round's first one are the same round.
const ROUND_MS: i64 = 2_000;

/// `<sha>..HEAD`, `<sha>^..<head>` and their three-dot forms, as a reviewer's brief names what to read.
static RANGE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\b([0-9a-f]{7,40}(?:\^|~[0-9]*)?)(\.\.\.?)(HEAD|[0-9a-f]{7,40})\b"));
/// `base <sha>` and `against <sha>`, with a word or a colon between.
static BASE: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:base|against)\b[^\n0-9a-f]{0,24}?\b([0-9a-f]{7,40})\b"));
/// `git diff <sha> <sha>` with two commits separated by a space, as a reviewer's brief names the merge's own diff.
static GIT_DIFF_PAIR: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\bgit diff (?:--\S+ )*([0-9a-f]{7,40}) (HEAD|[0-9a-f]{7,40})\b"));
static SHOW: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\bgit show (?:--\S+ )*(HEAD|[0-9a-f]{7,40})\b"));
/// The last line of `git diff --stat`.
static CHANGED: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(r"\b([0-9]+) files? changed(?:, ([0-9]+) insertions?\(\+\))?(?:, ([0-9]+) deletions?\(-\))?")
});
/// One line of `git diff --numstat`; a binary file has no counts.
static NUMSTAT: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"(?m)^([0-9]+|-)\t([0-9]+|-)\t\S"));
static LANE_ID: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| Regex::new(r"\blane-[0-9]+\b"));

/// The compiled static pattern, or the reason it could not be compiled.
fn pattern(compiled: &LazyLock<Result<Regex, regex::Error>>) -> Result<&Regex, &'static str> {
    (&**compiled).as_ref().map_err(|_| "invalid_pattern")
}

/// What labelling a job reads besides the archive.
pub struct LabelInputs<'a> {
    /// The metrics database, whose `call` rows hold the tokens and list price of each model call.
    pub metrics_db: &'a Path,
    /// The checkouts a job's files and commits may be in, the most likely first.
    pub repos: &'a [PathBuf],
    /// The trunk ref work branches from (`frank_settings::land::trunk_ref`). `None` leaves a size that needs it unknown.
    pub trunk: Option<&'a str>,
}

/// Labels the job that just ended, `records[0]`; the rest are the lanes under it. The last archive pass read their
/// transcripts part way or not at all, so each one's `lane_runs` row is written from its transcript first. Writes
/// nothing when the lane is a helper.
pub fn label_ended_job(
    conn: &Connection,
    records: &[LaneRecord],
    reviewer_seat: &str,
    playbook_of: fn(&str) -> Option<String>,
    inputs: &LabelInputs<'_>,
) -> anyhow::Result<()> {
    let Some(job) = records.first() else { return Ok(()) };
    if matches!(place_of(conn, job.parent.as_deref())?, Place::Helper) {
        return Ok(());
    }
    for record in records {
        refresh_lane(conn, record, reviewer_seat, playbook_of)?;
    }
    with_metrics(conn, inputs.metrics_db, |priced| label_job(conn, &job.id, inputs, priced))?.map(drop)
}

/// The jobs of this pass whose labels may be out of date: those with a lane this pass wrote at or under them, and
/// the labelled ones whose landing or failure is no longer what their row says. A class stored with no cause has the
/// one `cause_of` gave it, which is no difference.
const CHANGED_JOBS: &str = "WITH RECURSIVE touched(lane, parent) AS (
    SELECT lane, parent FROM lane_runs WHERE updated_at_ms = ?1
    UNION SELECT p.lane, p.parent FROM touched t JOIN lane_runs p ON p.lane = t.parent OR p.session_id = t.parent)
  SELECT lane FROM touched
  UNION SELECT l.lane FROM lane_results r JOIN lane_runs l ON l.lane = r.lane
    WHERE r.reason IS NOT NULL AND (r.landed IS NOT NULLIF(l.landed, 0)
      OR r.failure_class IS NOT l.failure_class
      OR (COALESCE(l.failure_cause, '') <> '' AND r.failure_cause IS NOT l.failure_cause))";

/// A revive shares its session with the attempt it continues, whose `lane_runs` row the upsert deletes, so that
/// attempt's labels would count the one job twice. A row `tools/lane-success.py` wrote (`checked_ms` set) is its own
/// and stays; a row written here never has one. A `history/` row is an older run's label: no live lane has that id,
/// and the live pass must not drop it, so it is kept out of this delete.
const DROP_REPLACED: &str = "DELETE FROM lane_results WHERE checked_ms IS NULL \
  AND lane NOT LIKE 'history/%' AND NOT EXISTS (SELECT 1 FROM lane_runs l WHERE l.lane = lane_results.lane)";

/// The columns of `lane_runs` the labels read. `history_tables` gives an older run the same ones.
const LANE_COLUMNS: &str = "lane, session_id, transcript, parent, seat, playbook, workspace, target_repo, ready_sha, head, \
  ready_at_ms, started_ms, wall_ms, landed, landed_sha, landed_at_ms, failure_class, failure_cause, model_time_ms, \
  tool_time_ms, build_sha, seat_text_sha, state, model_calls, models, model, thinking, total_tokens, cost_nano, updated_at_ms";
/// The older runs one archive pass takes at most, so the backfill adds seconds to a pass and not minutes.
/// `sessionSearch.backfillBytesPerPass` bounds the transcripts of those still on disk.
const HISTORY_ROWS_PER_PASS: i64 = 5_000;

/// How far the older runs are labelled: every `history_lane_runs` row up to `done_rowid`. No pass rewrites or deletes
/// those rows, so a row imported later has a higher rowid.
const HISTORY_CURSOR: &str = "CREATE TABLE IF NOT EXISTS main.label_history_cursor \
  (id INTEGER PRIMARY KEY CHECK (id = 1), done_rowid INTEGER NOT NULL)";
const HISTORY_DONE: &str = "SELECT COALESCE((SELECT done_rowid FROM main.label_history_cursor WHERE id = 1), 0)";
const HISTORY_PENDING: &str = "SELECT COALESCE((SELECT MAX(rowid) FROM main.history_lane_runs), 0) > \
  COALESCE((SELECT done_rowid FROM main.label_history_cursor WHERE id = 1), 0)";

/// Stored labels written before a label rule was fixed are relabelled in bounded batches, `REPAIR_PER_PASS` rows each
/// archive pass, so the repair never holds a pass for every job. The cursor is the last lane done.
const REPAIR_CURSOR: &str = "CREATE TABLE IF NOT EXISTS main.label_repair_cursor \
  (id INTEGER PRIMARY KEY CHECK (id = 1), done_lane TEXT NOT NULL)";
const REPAIR_DONE: &str = "SELECT COALESCE((SELECT done_lane FROM main.label_repair_cursor WHERE id = 1), '')";
const REPAIR_PENDING: &str = "SELECT EXISTS(SELECT 1 FROM lane_results WHERE lane > \
  COALESCE((SELECT done_lane FROM main.label_repair_cursor WHERE id = 1), ''))";
const REPAIR_JOBS: &str = "SELECT lane FROM lane_results WHERE lane > ?1 ORDER BY lane LIMIT ?2";
const REPAIR_PER_PASS: i64 = 100;

/// Finished top-level jobs with no `lane_results` row yet are labelled oldest first, up to `BACKLOG_PER_PASS` each archive
/// pass and for `BACKLOG_PASS_LIMIT`, so the backlog never holds a pass for every job. The cursor moves to each job before
/// its label runs: a job that fails, hangs or writes no row is passed over once, a failure reported by name, and never
/// picked again, so it cannot stall the jobs behind it.
const BACKLOG_CURSOR: &str = "CREATE TABLE IF NOT EXISTS main.label_backlog_cursor \
  (id INTEGER PRIMARY KEY CHECK (id = 1), done_ms INTEGER NOT NULL, done_lane TEXT NOT NULL)";
const BACKLOG_DONE: &str = "SELECT COALESCE((SELECT done_ms FROM main.label_backlog_cursor WHERE id = 1), -1), \
  COALESCE((SELECT done_lane FROM main.label_backlog_cursor WHERE id = 1), '')";
/// The jobs `label_job` writes rows for, as `place_of` places them: no parent, a parent that is a lead (`is_lead`, its
/// constants formatted in), or a parent with no row that is not a helper's lane. The same jobs `finished_job` accepts, so
/// a job taken here gets a row or is passed over. A helper's lane is not a job, so it is never taken.
fn backlog_jobs_sql() -> String {
    let seats = LEAD_SEATS.iter().map(|seat| format!("'{seat}'")).collect::<Vec<_>>().join(", ");
    format!("SELECT COALESCE(l.started_ms, 0), l.lane FROM lane_runs l \
  WHERE (l.parent IS NULL OR l.parent = '' \
    OR EXISTS (SELECT 1 FROM lane_runs p WHERE (p.lane = l.parent OR p.session_id = l.parent) \
      AND (p.playbook = '{LEAD_PLAYBOOK}' OR p.seat IN ({seats}))) \
    OR NOT EXISTS (SELECT 1 FROM lane_runs p WHERE p.lane = l.parent OR p.session_id = l.parent)) \
  AND (l.model_calls > 0 OR (l.model_calls IS NULL AND COALESCE(l.model, '') <> '')) \
  AND l.state IN ('completed', 'failed', 'cancelled', 'budget') \
  AND NOT EXISTS (SELECT 1 FROM lane_results r WHERE r.lane = l.lane) \
  AND (COALESCE(l.started_ms, 0), l.lane) > (?1, ?2) ORDER BY 1, 2 LIMIT ?3")
}

/// The one-time rewind of the backlog cursor: the cursor passed jobs a lead's child started, which the old `parent IS NULL`
/// rule skipped, so the cursor goes back to the start once and those jobs are taken.
const BACKLOG_BACKFILL_DONE: &str = "SELECT EXISTS(SELECT 1 FROM main.label_backlog_backfill WHERE id = 1)";
/// The backlog is bounded by how many jobs it reads and by how long it runs: at 1,000 a pass and the live 1,800-second
/// archive interval, 34,594 jobs take about a day. `BACKLOG_PASS_LIMIT` keeps one pass from running past a minute.
const BACKLOG_PER_PASS: i64 = 1_000;
const BACKLOG_PASS_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The one-time restart of the older-run labels: rows labelled before the `.md` playbook name was normalised have a
/// NULL kind or a seat's kind, so the history cursor is rewound once and every older run is labelled again.
const KIND_BACKFILL_DONE: &str = "SELECT EXISTS(SELECT 1 FROM main.label_kind_backfill WHERE id = 1)";
/// The one-time restart of the older-run labels for the project, the reviews and the price: older runs were labelled
/// with no project, no reviews found by folder and no price counted (`folder_project`, `REVIEWS_OF_JOB`).
const SOURCE_BACKFILL_DONE: &str = "SELECT EXISTS(SELECT 1 FROM main.label_source_backfill WHERE id = 1)";
/// The one-time restart of the older-run labels for the review head: a review head of 7 to 39 characters was dropped, so
/// its job got no review head and no size (`REVIEWS_OF_JOB`, `reviews_of`).
const HEAD_BACKFILL_DONE: &str = "SELECT EXISTS(SELECT 1 FROM main.label_head_backfill WHERE id = 1)";

/// The backlog cursor and the next batch of jobs after it, oldest first.
fn backlog_batch(conn: &Connection) -> anyhow::Result<((i64, String), Vec<(i64, String)>)> {
    let done: (i64, String) = conn.query_row(BACKLOG_DONE, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let batch = conn
        .prepare(&backlog_jobs_sql())?
        .query_map(params![done.0, done.1, BACKLOG_PER_PASS], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok((done, batch))
}

/// Moves the backlog cursor to the job `(started, lane)`.
fn set_backlog_cursor(conn: &Connection, started: i64, lane: &str) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO label_backlog_cursor (id, done_ms, done_lane) VALUES (1, ?1, ?2) \
         ON CONFLICT(id) DO UPDATE SET done_ms = excluded.done_ms, done_lane = excluded.done_lane",
        params![started, lane],
    )
}

/// The first step of a batch: who is whom among the older runs, and the batch's rows. `history_seed` holds the next
/// `?2` rows after rowid `?1` (`fresh`), and the other runs of their lane numbers, whose ids change when a lane number
/// gains a second run.
const HISTORY_SEEDS: [&str; 7] = [
    "CREATE TEMP TABLE history_ids AS SELECT rowid AS rid, source, lane, NULLIF(session_id, '') AS session_id, \
       NULLIF(parent, '') AS parent, started_ms FROM main.history_lane_runs",
    "CREATE UNIQUE INDEX temp.history_ids_rid ON history_ids(rid)",
    "CREATE INDEX temp.history_ids_lane ON history_ids(source, lane, started_ms)",
    "CREATE INDEX temp.history_ids_session ON history_ids(source, session_id)",
    "CREATE INDEX temp.history_ids_parent ON history_ids(source, parent)",
    "CREATE TEMP TABLE history_seed (rid INTEGER PRIMARY KEY, fresh INTEGER NOT NULL)",
    "INSERT INTO temp.history_seed SELECT rid, 1 FROM temp.history_ids WHERE rid > ?1 ORDER BY rid LIMIT ?2",
];

/// The second step: the rows the batch's labels read (`history_scope`: the seeds, every run under one, the reviewers
/// of a seed's commit and each one's parent) under the names `label_job` reads. An older run gets the lane id
/// `history/<source>/<lane>`, with `@<started_ms>` added when its lane has more than one older run, and its parent and
/// session are read under the same ids. A run the live table already holds is skipped by identity, never by date: the
/// live table may have a fixture row older than every real run. A child of such a run keeps the live run as parent.
fn history_tables() -> [String; 17] {
    [
        "INSERT OR IGNORE INTO temp.history_seed SELECT s.rid, 0 FROM temp.history_seed t \
           JOIN temp.history_ids k ON k.rid = t.rid JOIN temp.history_ids s ON s.source = k.source AND s.lane = k.lane"
            .to_owned(),
        "CREATE TEMP TABLE history_scope (rid INTEGER PRIMARY KEY)".to_owned(),
        "INSERT INTO temp.history_scope WITH RECURSIVE t(rid) AS ( \
           SELECT rid FROM temp.history_seed \
           UNION SELECT c.rid FROM t CROSS JOIN temp.history_ids k ON k.rid = t.rid \
             CROSS JOIN temp.history_ids c ON c.source = k.source AND c.parent IN (k.lane, k.session_id)) \
         SELECT rid FROM t"
            .to_owned(),
        "INSERT OR IGNORE INTO temp.history_scope SELECT k.rid FROM main.history_review_runs r \
           JOIN temp.history_ids k ON k.source = r.source AND k.lane = r.run_key \
           WHERE substr(lower(r.head_sha), 1, 7) IN ( \
             SELECT substr(lower(h.ready_sha), 1, 7) FROM temp.history_seed s \
               CROSS JOIN main.history_lane_runs h ON h.rowid = s.rid \
             UNION SELECT substr(lower(h.head), 1, 7) FROM temp.history_seed s \
               CROSS JOIN main.history_lane_runs h ON h.rowid = s.rid)"
            .to_owned(),
        "INSERT OR IGNORE INTO temp.history_scope SELECT p.rid FROM temp.history_scope s \
           CROSS JOIN temp.history_ids k ON k.rid = s.rid \
           CROSS JOIN temp.history_ids p ON (p.source = k.source AND p.lane = k.parent) \
             OR (p.source = k.source AND p.session_id = k.parent)"
            .to_owned(),
        "CREATE TEMP TABLE history_key AS SELECT k.rid, k.source, k.lane, k.started_ms, \
           'history/' || k.source || '/' || k.lane || CASE WHEN EXISTS (SELECT 1 FROM temp.history_ids d \
             WHERE d.source = k.source AND d.lane = k.lane AND d.rid <> k.rid) THEN '@' || k.started_ms ELSE '' END AS key, \
           (SELECT l.lane FROM main.lane_runs l WHERE (l.lane = k.lane OR l.session_id = k.session_id) \
             AND l.started_ms = k.started_ms LIMIT 1) AS live, \
           (SELECT p.rid FROM temp.history_ids p WHERE (p.source = k.source AND p.lane = k.parent) \
             OR (p.source = k.source AND p.session_id = k.parent) \
             ORDER BY p.started_ms > k.started_ms, p.started_ms DESC LIMIT 1) AS parent_rid \
         FROM temp.history_scope s CROSS JOIN temp.history_ids k ON k.rid = s.rid"
            .to_owned(),
        "CREATE UNIQUE INDEX temp.history_key_rid ON history_key(rid)".to_owned(),
        "CREATE INDEX temp.history_key_lane ON history_key(source, lane, started_ms)".to_owned(),
        format!(
            "CREATE TEMP TABLE lane_runs AS \
             SELECT k.key AS lane, 'history/' || h.source || '/' || COALESCE(h.session_id, '') AS session_id, \
               COALESCE(h.transcript, '') AS transcript, \
               CASE WHEN p.rid IS NULL THEN 'history/' || h.source || '/' || NULLIF(h.parent, '') \
                 ELSE COALESCE(p.live, p.key) END AS parent, \
               h.seat, h.playbook, h.workspace, h.target_repo, h.ready_sha, h.head, h.ready_at_ms, h.started_ms, h.wall_ms, \
               h.landed, h.landed_sha, h.landed_at_ms, h.failure_class, h.failure_cause, h.model_time_ms, h.tool_time_ms, \
               h.build_sha, h.seat_text_sha, h.state, h.model_calls, h.models, h.model, h.thinking, h.total_tokens, \
               h.cost_nano, h.updated_at_ms \
             FROM temp.history_key k CROSS JOIN main.history_lane_runs h ON h.rowid = k.rid \
               LEFT JOIN temp.history_key p ON p.rid = k.parent_rid \
             WHERE k.live IS NULL \
             UNION ALL SELECT {LANE_COLUMNS} FROM main.lane_runs WHERE lane IN ( \
               SELECT p.live FROM temp.history_key k CROSS JOIN temp.history_key p ON p.rid = k.parent_rid)"
        ),
        "CREATE INDEX temp.history_lane_runs_lane ON lane_runs(lane)".to_owned(),
        "CREATE INDEX temp.history_lane_runs_session ON lane_runs(session_id)".to_owned(),
        "CREATE INDEX temp.history_lane_runs_parent ON lane_runs(parent)".to_owned(),
        "CREATE INDEX temp.history_lane_runs_transcript ON lane_runs(transcript)".to_owned(),
        "CREATE TEMP TABLE review_runs AS SELECT -h.rowid AS id, \
           COALESCE((SELECT k.key FROM temp.history_key k WHERE k.source = h.source AND k.lane = h.run_key \
             ORDER BY k.started_ms > h.started_ms, k.started_ms DESC LIMIT 1), 'history/' || h.source || '/' || h.run_key) AS run_key, \
           h.started_ms, h.head_sha, h.repo_range, h.brief_sha256, h.models, h.model, h.thinking, h.state, \
           h.overall_correctness, h.verdict_line \
         FROM main.history_review_runs h \
         WHERE NOT EXISTS (SELECT 1 FROM main.review_runs r WHERE r.run_key = h.run_key AND r.started_ms = h.started_ms)"
            .to_owned(),
        "CREATE INDEX temp.history_review_runs_id ON review_runs(id)".to_owned(),
        "CREATE INDEX temp.history_review_runs_run ON review_runs(run_key)".to_owned(),
        "CREATE INDEX temp.history_review_runs_head ON review_runs(head_sha)".to_owned(),
    ]
}

/// The batch's rows: the fresh ones last, so the cursor moves only when the relabelled ones are done too.
const HISTORY_BATCH: &str = "SELECT s.rid, s.fresh, k.key, 'history/' || k.source || '/' || k.lane, k.live IS NULL, \
  COALESCE(h.transcript, '') FROM temp.history_seed s CROSS JOIN temp.history_key k ON k.rid = s.rid \
  CROSS JOIN main.history_lane_runs h ON h.rowid = s.rid ORDER BY s.fresh, s.rid";

/// Drops the batch's tables, every one by its `temp.` name, so the live tables are never named.
const DROP_HISTORY_TABLES: &str = "DROP TABLE IF EXISTS temp.lane_runs; DROP TABLE IF EXISTS temp.review_runs; \
  DROP TABLE IF EXISTS temp.history_key; DROP TABLE IF EXISTS temp.history_scope; \
  DROP TABLE IF EXISTS temp.history_seed; DROP TABLE IF EXISTS temp.history_ids;";

/// Labels the next batch of older runs after the cursor, at most `rows` of them and about `bytes` of transcripts, and
/// returns how many finished jobs it read. A job that cannot be labelled goes to `failed` and is not tried again,
/// except one a lock refused: the batch stops there and a later call takes it again.
fn label_history_batch(
    conn: &Connection,
    inputs: &LabelInputs<'_>,
    rows: i64,
    bytes: u64,
    failed: &mut Vec<(String, anyhow::Error)>,
) -> anyhow::Result<usize> {
    let done: i64 = conn.query_row(HISTORY_DONE, [], |row| row.get(0))?;
    let batch = history_batch(conn, inputs, done, rows, bytes, failed);
    // On an error too: the connection goes on to read the live tables by these names.
    conn.execute_batch(DROP_HISTORY_TABLES)?;
    let (jobs, reached) = batch?;
    if reached > done {
        conn.execute(
            "INSERT INTO label_history_cursor (id, done_rowid) VALUES (1, ?1) \
             ON CONFLICT(id) DO UPDATE SET done_rowid = excluded.done_rowid",
            params![reached],
        )?;
    }
    Ok(jobs)
}

/// The jobs read and the rowid the cursor may move to.
fn history_batch(
    conn: &Connection,
    inputs: &LabelInputs<'_>,
    done: i64,
    rows: i64,
    bytes: u64,
    failed: &mut Vec<(String, anyhow::Error)>,
) -> anyhow::Result<(usize, i64)> {
    conn.execute_batch(DROP_HISTORY_TABLES)?;
    let (setup, seed) = HISTORY_SEEDS.split_at(HISTORY_SEEDS.len() - 1);
    for statement in setup {
        conn.execute(statement, [])?;
    }
    conn.execute(seed[0], params![done, rows])?;
    for statement in history_tables() {
        conn.execute(&statement, [])?;
    }
    let batch: Vec<(i64, bool, String, String, bool, String)> = conn
        .prepare(HISTORY_BATCH)?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let (mut jobs, mut reached, mut read) = (0, done, 0_u64);
    for (rowid, fresh, key, plain, older, transcript) in batch {
        if fresh && read >= bytes && reached > done {
            break;
        }
        let labelled = (|| -> anyhow::Result<bool> {
            // A lane number that gained a second run: the label under its old id would count that run twice.
            if key != plain {
                conn.execute("DELETE FROM lane_results WHERE lane = ?1", params![plain])?;
            }
            if older { label_job(conn, &key, inputs, false) } else { Ok(false) }
        })();
        match labelled {
            Ok(job) => jobs += usize::from(job),
            Err(error) => {
                let locked = matches!(LostCause::of_error(&error), Some(LostCause::DatabaseLock));
                failed.push((key, error));
                if locked {
                    break;
                }
            }
        }
        if fresh {
            reached = rowid;
            read = read.saturating_add(resolve_transcript(Path::new(&transcript)).and_then(|path| fs::metadata(path).ok()).map_or(0, |meta| meta.len()));
        }
    }
    Ok((jobs, reached))
}

/// The already-labelled jobs whose model label may have counted a side call: the labels read `mixed` before the
/// turn-only model list was repaired. A job that really used two turn models stays `mixed`, and the marker keeps
/// this pass from running again.
const MIXED_MODEL_JOBS: &str = "SELECT lane FROM lane_results WHERE lane NOT LIKE 'history/%' \
  AND (owner_model = 'mixed' OR writer_model = 'mixed' OR helper_writer_model = 'mixed' OR reviewer_model = 'mixed')";

/// Whether the one-time model-label repair has run (`label_model_backfill`).
fn model_backfill_done(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM label_model_backfill WHERE id = 1)", [], |row| row.get(0))
}

/// Model labels count the calls that did a lane's work (`purpose = turn`), not side calls (`memory`, `compaction`,
/// `advisor` and any other purpose). Rows written before that rule keep a side-call model in `models`, so this
/// recomputes the multi-model `lane_runs` rows from the attached metrics index and copies the repaired list to their
/// `review_runs` rows. A row whose recorded attempts the metrics index does not hold in full is left as it is, and
/// `review_runs` is updated only for the lanes this repair changed.
fn repair_models_from_metrics(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS temp.label_model_attempts;
         CREATE TEMP TABLE label_model_attempts (lane TEXT PRIMARY KEY, attempts INTEGER NOT NULL);
         INSERT INTO temp.label_model_attempts (lane, attempts)
         WITH RECURSIVE parts(lane, rest, attempts) AS (
           SELECT lane, models || ', ', 0 FROM main.lane_runs
           WHERE instr(COALESCE(models, ''), ', ') > 0
           UNION ALL
           SELECT lane,
             substr(rest, instr(rest, ', ') + 2),
             attempts + CAST(substr(substr(rest, 1, instr(rest, ', ') - 1),
               length(rtrim(substr(rest, 1, instr(rest, ', ') - 1), '0123456789')) + 1) AS INTEGER)
           FROM parts WHERE rest <> ''
         )
         SELECT lane, attempts FROM parts WHERE rest = '';
         DROP TABLE IF EXISTS temp.label_model_stats;
         CREATE TEMP TABLE label_model_stats (lane TEXT PRIMARY KEY, stats TEXT);
         INSERT INTO temp.label_model_stats (lane, stats)
         SELECT l.lane,
           (SELECT sum(x.calls) || '|' || group_concat(
              CASE WHEN x.turn_calls > 0 THEN x.model || ' ' || x.turn_calls END,
              ', ' ORDER BY x.turn_calls DESC, x.model)
              FROM (SELECT COALESCE(NULLIF(k.model_served, ''), k.model_requested) AS model,
                           sum(CASE WHEN k.purpose = 'turn' THEN 1 ELSE 0 END) AS turn_calls,
                           count(*) AS calls
                    FROM metrics.call k WHERE k.session_id = l.session_id AND k.copied = 0
                    GROUP BY 1) x)
         FROM main.lane_runs l
         WHERE instr(COALESCE(l.models, ''), ', ') > 0;
         DROP TABLE IF EXISTS temp.label_model_repair;
         CREATE TEMP TABLE label_model_repair (lane TEXT PRIMARY KEY, model TEXT NOT NULL, models TEXT NOT NULL);
         INSERT INTO temp.label_model_repair (lane, model, models)
         SELECT q.lane,
           rtrim(rtrim(substr(q.models, 1, instr(q.models || ', ', ', ') - 1), '0123456789'), ' '),
           q.models
         FROM (SELECT s.lane AS lane,
                 substr(s.stats, instr(s.stats, '|') + 1) AS models,
                 CAST(substr(s.stats, 1, instr(s.stats, '|') - 1) AS INTEGER) AS calls
               FROM temp.label_model_stats s WHERE s.stats IS NOT NULL) q
         JOIN temp.label_model_attempts a ON a.lane = q.lane
         JOIN main.lane_runs l ON l.lane = q.lane
         WHERE q.models <> ''
           AND q.calls >= a.attempts
           AND a.attempts >= l.model_calls;
         DELETE FROM temp.label_model_repair WHERE EXISTS (
           SELECT 1 FROM main.lane_runs l WHERE l.lane = label_model_repair.lane
             AND l.model IS label_model_repair.model AND l.models IS label_model_repair.models);
         UPDATE main.lane_runs SET
           model = (SELECT r.model FROM temp.label_model_repair r WHERE r.lane = lane_runs.lane),
           models = (SELECT r.models FROM temp.label_model_repair r WHERE r.lane = lane_runs.lane)
         WHERE lane IN (SELECT lane FROM temp.label_model_repair);
         UPDATE main.review_runs SET
           model = (SELECT r.model FROM temp.label_model_repair r WHERE r.lane = review_runs.run_key),
           models = (SELECT r.models FROM temp.label_model_repair r WHERE r.lane = review_runs.run_key)
         WHERE run_key IN (SELECT lane FROM temp.label_model_repair)
           AND EXISTS (SELECT 1 FROM temp.label_model_repair r WHERE r.lane = review_runs.run_key
             AND (r.model IS NOT review_runs.model OR r.models IS NOT review_runs.models));
         DROP TABLE temp.label_model_repair;
         DROP TABLE temp.label_model_stats;
         DROP TABLE temp.label_model_attempts;",
    )
}

/// Labels every job the pass that started at `now_ms` changed, then the next batch of older runs not yet labelled
/// (`backfill_bytes` of their transcripts). One job that cannot be labelled is reported by name and the rest go on.
pub(super) fn label_changed_jobs(
    conn: &Connection,
    now_ms: i64,
    inputs: &LabelInputs<'_>,
    backfill_bytes: u64,
    report: &mut Report,
) -> anyhow::Result<()> {
    conn.execute(DROP_REPLACED, [])?;
    conn.execute(HISTORY_CURSOR, [])?;
    conn.execute(REPAIR_CURSOR, [])?;
    conn.execute(BACKLOG_CURSOR, [])?;
    let kind_due = !conn.query_row(KIND_BACKFILL_DONE, [], |row| row.get::<_, bool>(0))?;
    let source_due = !conn.query_row(SOURCE_BACKFILL_DONE, [], |row| row.get::<_, bool>(0))?;
    let head_due = !conn.query_row(HEAD_BACKFILL_DONE, [], |row| row.get::<_, bool>(0))?;
    let backlog_due = !conn.query_row(BACKLOG_BACKFILL_DONE, [], |row| row.get::<_, bool>(0))?;
    if kind_due || source_due || head_due || backlog_due {
        let tx = conn.unchecked_transaction()?;
        if kind_due {
            tx.execute_batch(&format!(
                "DELETE FROM main.label_history_cursor; \
                 INSERT INTO main.label_kind_backfill (id, done_ms) VALUES (1, {now_ms});"
            ))?;
        }
        if source_due {
            tx.execute_batch(&format!(
                "DELETE FROM main.label_history_cursor; \
                 INSERT INTO main.label_source_backfill (id, done_ms) VALUES (1, {now_ms});"
            ))?;
        }
        if head_due {
            tx.execute_batch(&format!(
                "DELETE FROM main.label_history_cursor; \
                 INSERT INTO main.label_head_backfill (id, done_ms) VALUES (1, {now_ms});"
            ))?;
        }
        if backlog_due {
            tx.execute_batch(&format!(
                "DELETE FROM main.label_backlog_cursor; \
                 INSERT INTO main.label_backlog_backfill (id, done_ms) VALUES (1, {now_ms});"
            ))?;
        }
        tx.commit()?;
    }
    let older: bool = conn.query_row(HISTORY_PENDING, [], |row| row.get(0))?;
    let changed: Vec<String> = conn
        .prepare(CHANGED_JOBS)?
        .query_map(params![now_ms], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let repaired = model_backfill_done(conn)?;
    let repair: bool = conn.query_row(REPAIR_PENDING, [], |row| row.get(0))?;
    let (backlog_done, backlog) = backlog_batch(conn)?;
    if changed.is_empty() && repaired && !older && !repair && backlog.is_empty() {
        return Ok(());
    }
    with_metrics(conn, inputs.metrics_db, |priced| {
        let mut lanes = changed;
        let mut upkeep = false;
        let mut complete = true;
        if priced && !repaired {
            match repair_models_from_metrics(conn) {
                Ok(()) => upkeep = true,
                Err(error) => {
                    let error = anyhow::Error::from(error);
                    lose_or_warn(report, "job label model repair", &error);
                }
            }
        }
        if upkeep {
            match conn.prepare(MIXED_MODEL_JOBS).and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            }) {
                Ok(mixed) => {
                    for lane in mixed {
                        if !lanes.contains(&lane) {
                            lanes.push(lane);
                        }
                    }
                }
                Err(error) => {
                    let error = anyhow::Error::from(error);
                    lose_or_warn(report, "job label mixed lanes", &error);
                    complete = false;
                }
            }
        }
        for lane in &lanes {
            if let Err(error) = label_job(conn, lane, inputs, priced) {
                lose_or_warn(report, &format!("job labels (lane {lane})"), &error);
                complete = false;
            }
        }
        if upkeep
            && complete
            && let Err(error) = conn.execute(
                "INSERT OR IGNORE INTO label_model_backfill (id, done_ms) VALUES (1, ?1)",
                params![now_ms],
            )
        {
            let error = anyhow::Error::from(error);
            lose_or_warn(report, "job label model backfill marker", &error);
        }
        let repair = conn
            .query_row(REPAIR_DONE, [], |row| row.get::<_, String>(0))
            .and_then(|done_lane| {
                let lanes = conn
                    .prepare(REPAIR_JOBS)?
                    .query_map(params![done_lane, REPAIR_PER_PASS], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok((done_lane, lanes))
            });
        match repair {
            Ok((done_lane, repair_lanes)) => {
                let mut reached = done_lane.clone();
                for lane in repair_lanes {
                    match label_job(conn, &lane, inputs, priced) {
                        Ok(_) => reached = lane,
                        Err(error) => {
                            let error = anyhow::Error::from(error);
                            lose_or_warn(report, &format!("job label repair (lane {lane})"), &error);
                            if matches!(LostCause::of_error(&error), Some(LostCause::DatabaseLock)) {
                                break;
                            }
                            reached = lane;
                        }
                    }
                }
                if reached != done_lane
                    && let Err(error) = conn.execute(
                        "INSERT INTO label_repair_cursor (id, done_lane) VALUES (1, ?1) \
                         ON CONFLICT(id) DO UPDATE SET done_lane = excluded.done_lane",
                        params![reached],
                    )
                {
                    let error = anyhow::Error::from(error);
                    lose_or_warn(report, "job label repair cursor", &error);
                }
            }
            Err(error) => {
                let error = anyhow::Error::from(error);
                lose_or_warn(report, "job label repair", &error);
            }
        }
        // The cursor moves to a job before its label runs, so a label that hangs or kills the pass is passed over on the
        // next one instead of being picked first again. A lock sends the cursor back to the job before it.
        let started_pass = std::time::Instant::now();
        let mut before = backlog_done;
        for (started, lane) in backlog {
            if started_pass.elapsed() >= BACKLOG_PASS_LIMIT {
                break;
            }
            if let Err(error) = set_backlog_cursor(conn, started, &lane) {
                let error = anyhow::Error::from(error);
                lose_or_warn(report, "job label backlog cursor", &error);
                break;
            }
            if let Err(error) = label_job(conn, &lane, inputs, priced) {
                let error = anyhow::Error::from(error);
                lose_or_warn(report, &format!("job labels (lane {lane})"), &error);
                if matches!(LostCause::of_error(&error), Some(LostCause::DatabaseLock)) {
                    if let Err(error) = set_backlog_cursor(conn, before.0, &before.1) {
                        let error = anyhow::Error::from(error);
                        lose_or_warn(report, "job label backlog cursor", &error);
                    }
                    break;
                }
            }
            before = (started, lane);
        }
        if older {
            let mut failed = Vec::new();
            if let Err(error) = label_history_batch(conn, inputs, HISTORY_ROWS_PER_PASS, backfill_bytes, &mut failed) {
                lose_or_warn(report, "older job labels", &error);
            }
            for (lane, error) in failed {
                lose_or_warn(report, &format!("job labels (lane {lane})"), &error);
            }
        }
    })
}

/// What `label_all_jobs` did: the finished jobs it read, and each job whose labels it could not write, by name.
pub struct Filled {
    pub jobs: usize,
    pub failed: Vec<String>,
}

/// Labels every finished job on `lane_runs` and `history_lane_runs`, the months held, with the same `label_job` the
/// job-end path uses, so a back-filled row and a new one cannot differ. Each row is rewritten from the same inputs, so a second run changes
/// nothing. A job that cannot be labelled is named and the rest go on.
pub fn label_all_jobs(conn: &Connection, inputs: &LabelInputs<'_>) -> anyhow::Result<Filled> {
    conn.execute(DROP_REPLACED, [])?;
    conn.execute(HISTORY_CURSOR, [])?;
    conn.execute("DELETE FROM label_history_cursor", [])?;
    let lanes: Vec<String> = conn
        .prepare(
            "SELECT lane FROM lane_runs WHERE (model_calls > 0 OR (model_calls IS NULL AND COALESCE(model, '') <> '')) \
             AND state IN ('completed', 'failed', 'cancelled', 'budget') ORDER BY started_ms, lane",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut failed = Vec::new();
    let mut older_jobs = 0;
    with_metrics(conn, inputs.metrics_db, |priced| -> anyhow::Result<()> {
        let mut repaired_now = false;
        if priced {
            match model_backfill_done(conn) {
                Ok(true) => {}
                Ok(false) => match repair_models_from_metrics(conn) {
                    Ok(()) => repaired_now = true,
                    Err(error) => failed.push(format!("model repair: {error}")),
                },
                Err(error) => failed.push(format!("model backfill state: {error}")),
            }
        }
        for lane in &lanes {
            if let Err(error) = label_job(conn, lane, inputs, priced) {
                failed.push(format!("{lane}: {error:#}"));
            }
        }
        if repaired_now && failed.is_empty() {
            let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
            if let Err(error) = conn.execute(
                "INSERT OR IGNORE INTO label_model_backfill (id, done_ms) VALUES (1, ?1)",
                params![now_ms],
            ) {
                failed.push(format!("model backfill marker: {error}"));
            }
        }
        let mut older = Vec::new();
        // A lock that refuses the same row again leaves the cursor where it was: the fill stops and names it.
        let mut done = -1;
        while conn.query_row(HISTORY_PENDING, [], |row| row.get::<_, bool>(0))? {
            let at: i64 = conn.query_row(HISTORY_DONE, [], |row| row.get(0))?;
            if at == done {
                break;
            }
            done = at;
            older_jobs += label_history_batch(conn, inputs, HISTORY_ROWS_PER_PASS, u64::MAX, &mut older)?;
        }
        failed.extend(older.into_iter().map(|(lane, error)| format!("{lane}: {error:#}")));
        Ok(())
    })??;
    Ok(Filled { jobs: lanes.len() + older_jobs, failed })
}

/// Runs `work` with the metrics database attached as `metrics`, telling it whether that database can be read.
fn with_metrics<T>(conn: &Connection, metrics_db: &Path, work: impl FnOnce(bool) -> T) -> anyhow::Result<T> {
    let attached = metrics_db.is_file()
        && conn.execute("ATTACH DATABASE ?1 AS metrics", params![metrics_db.to_string_lossy()]).is_ok();
    let done = work(attached && conn.prepare(CALLS_OF_SESSION).is_ok());
    if attached {
        conn.execute("DETACH DATABASE metrics", []).context("detach the metrics index")?;
    }
    Ok(done)
}

/// Writes the full `lane_runs` row of `record`'s lane from its transcript, as an archive pass does, unless a pass has
/// read the file at its present size and the row says how the lane ended: a lane killed between two calls adds nothing
/// to its file. A transcript that cannot be read leaves the row as it is.
fn refresh_lane(
    conn: &Connection,
    record: &LaneRecord,
    reviewer_seat: &str,
    playbook_of: fn(&str) -> Option<String>,
) -> anyhow::Result<()> {
    let Some(path) = record.transcript.as_deref().and_then(|path| resolve_transcript(Path::new(path))) else {
        return Ok(());
    };
    let Ok(size) = fs::metadata(&path).map(|meta| i64::try_from(meta.len()).unwrap_or(i64::MAX)) else { return Ok(()) };
    let read: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM lane_runs l JOIN archived_file f ON f.path = l.transcript \
         WHERE l.lane = ?1 AND l.seat IS NOT NULL AND l.state IS ?3 AND f.size = ?2 AND f.mtime_ms >= 0)",
        params![record.id, size, record.state],
        |row| row.get(0),
    )?;
    if read {
        return Ok(());
    }
    let Some(mut run) = synthesize_lane_run(&path, &record.id, Some(record), reviewer_seat, playbook_of) else {
        return Ok(());
    };
    // A report still matching this transcript stands: the archive pass refills a cleared one after its
    // own upsert, but this refresh has no backfill step, so a matching one must not be erased. A stale
    // one (a revive appended a new result) is cleared for the next pass to refill.
    let stored: Option<String> = conn
        .query_row("SELECT report FROM lane_runs WHERE lane = ?1", params![record.id], |row| row.get(0))
        .optional()?
        .flatten();
    let current = frank_session::session::SessionManager::open_read_only(&path)
        .ok()
        .and_then(|manager| frank_session::session::lane_report::shown_report(&manager).ok().flatten());
    run.report = stored.filter(|stored| {
        current.as_deref().is_some_and(|text| {
            stored == text
                || stored
                    .split_once("\n[report cut at ")
                    .is_some_and(|(prefix, _)| text.starts_with(prefix))
        })
    });
    run.source = FRANK_SOURCE.to_owned();
    run.workspace = workspace(&file_root(&path)?, &path);
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    upsert_lane(&tx, &run, now_ms)?;
    tx.commit()?;
    Ok(())
}

/// Where a lane stands: a job of its own, a job a lead started, or a helper of the lane that started it.
enum Place {
    Top,
    Under(String),
    Helper,
}

/// The place of a lane whose stored parent is `parent`: a lane id, or the session id of the chat or lane it was
/// started from. A parent lane with no row is not known to be a lead, so its child is a helper.
fn place_of(conn: &Connection, parent: Option<&str>) -> rusqlite::Result<Place> {
    let Some(parent) = parent.filter(|parent| !parent.is_empty()) else { return Ok(Place::Top) };
    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT lane, seat, playbook FROM lane_runs WHERE lane = ?1 OR session_id = ?1 ORDER BY lane <> ?1 LIMIT 1",
            params![parent],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some((lane, seat, playbook))
            if is_lead(seat.as_deref(), playbook.as_deref()) =>
        {
            Place::Under(lane)
        }
        Some(_) => Place::Helper,
        None if parent.rsplit('/').next().is_some_and(|last| last.starts_with("lane-")) => Place::Helper,
        None => Place::Top,
    })
}

/// What `lane_runs` and the admission facts hold about the job itself.
struct Job {
    /// Whether it ran to its own end, not failed, cancelled or out of budget.
    completed: bool,
    parent: Option<String>,
    seat: Option<String>,
    playbook: Option<String>,
    workspace: String,
    target_repo: Option<String>,
    /// The commit the job handed over: the one it reported READY, else its last.
    handed: Option<String>,
    /// When it did, or when it ended.
    handed_ms: Option<i64>,
    landed: Option<i64>,
    /// The commit that landed the job and when it reached the trunk: the job's own lane when that one landed, else the
    /// lane under it that did (`LANDING_OF_JOB`).
    landed_sha: Option<String>,
    landed_at_ms: Option<i64>,
    failure_class: Option<String>,
    failure_cause: Option<String>,
    wall_ms: Option<i64>,
    model_time_ms: Option<i64>,
    tool_time_ms: Option<i64>,
    build_sha: Option<String>,
    seat_text_sha: Option<String>,
    experiment: Option<String>,
    arm: Option<String>,
    agents_running: Option<i64>,
}

/// The landing of the job whose tree starts at `?1`: its own lane when that one landed, else the lane under it that
/// did, the one started last when several did. `landed` stays the job's own lane's flag.
const LANDING_OF_JOB: &str = "WITH RECURSIVE tree(lane, session_id) AS (\
  SELECT lane, session_id FROM lane_runs WHERE lane = ?1 \
  UNION SELECT c.lane, c.session_id FROM tree t JOIN lane_runs c ON c.parent IN (t.lane, t.session_id)) \
 SELECT l.landed_sha, l.landed_at_ms FROM tree t CROSS JOIN lane_runs l ON l.lane = t.lane \
 WHERE l.landed <> 0 AND COALESCE(l.landed_sha, '') <> '' \
 ORDER BY l.lane <> ?1, l.landed_at_ms IS NULL, l.landed_at_ms DESC, l.started_ms DESC, l.lane LIMIT 1";

/// The job `lane` is, or `None` while it runs and when it made no model call.
fn finished_job(conn: &Connection, lane: &str) -> rusqlite::Result<Option<Job>> {
    let Some(mut job) = conn.query_row(
        "SELECT l.parent, l.seat, l.playbook, COALESCE(l.workspace, ''), COALESCE(l.target_repo, f.target_repo), \
           COALESCE(l.ready_sha, l.head), COALESCE(l.ready_at_ms, l.started_ms + l.wall_ms), NULLIF(l.landed, 0), \
           l.failure_class, l.failure_cause, l.wall_ms, l.model_time_ms, l.tool_time_ms, l.build_sha, l.seat_text_sha, \
           f.experiment, f.arm, f.agents_running_at_start, l.state = 'completed' \
         FROM lane_runs l LEFT JOIN lane_facts f ON f.lane = l.lane \
         WHERE l.lane = ?1 AND (l.model_calls > 0 OR (l.model_calls IS NULL AND COALESCE(l.model, '') <> '')) \
           AND l.state IN ('completed', 'failed', 'cancelled', 'budget')",
        params![lane],
        |row| {
            Ok(Job {
                parent: row.get(0)?,
                seat: row.get(1)?,
                playbook: row.get::<_, Option<String>>(2)?.map(|name| name.strip_suffix(".md").unwrap_or(&name).to_owned()),
                workspace: row.get(3)?,
                target_repo: row.get(4)?,
                handed: row.get(5)?,
                handed_ms: row.get(6)?,
                landed: row.get(7)?,
                failure_class: row.get(8)?,
                failure_cause: row.get(9)?,
                wall_ms: row.get(10)?,
                model_time_ms: row.get(11)?,
                tool_time_ms: row.get(12)?,
                build_sha: row.get(13)?,
                seat_text_sha: row.get(14)?,
                experiment: row.get(15)?,
                arm: row.get(16)?,
                agents_running: row.get(17)?,
                completed: row.get(18)?,
                landed_sha: None,
                landed_at_ms: None,
            })
        },
    )
    .optional()? else {
        return Ok(None);
    };
    let landing: Option<(String, Option<i64>)> = conn
        .prepare_cached(LANDING_OF_JOB)?
        .query_row(params![lane], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    if let Some((sha, at)) = landing {
        job.landed_sha = Some(sha);
        job.landed_at_ms = at;
    }
    Ok(Some(job))
}

/// One lane of a job: the job itself or a lane at any depth under it.
struct TreeLane {
    lane: String,
    session_id: String,
    transcript: String,
    seat: Option<String>,
    model: Option<String>,
    level: Option<String>,
    model_calls: Option<i64>,
    total_tokens: Option<i64>,
    cost_nano: Option<i64>,
}

impl TreeLane {
    /// Whether the lane made a model call: a live row records `model_calls`, while an older history row records
    /// only `model`, so a row without `model_calls` made a call when it names a model.
    fn made_calls(&self) -> bool {
        self.model_calls.map_or(self.model.is_some(), |calls| calls > 0)
    }
}

/// The job `lane` first, then every lane under it in start order. A revived lane keeps its old parent id, so the
/// lanes whose own transcript is filed under the job transcript's folder (`<transcript>` without `.jsonl`) belong
/// to it too; that folder is the one `task` children are saved in.
fn tree_of(conn: &Connection, lane: &str) -> rusqlite::Result<Vec<TreeLane>> {
    let transcript: String = conn
        .query_row("SELECT COALESCE(transcript, '') FROM lane_runs WHERE lane = ?1", params![lane], |row| row.get(0))
        .optional()?
        .unwrap_or_default();
    let mut plain = plain_path(Path::new(&transcript));
    let prefix = if plain.extension().and_then(|extension| extension.to_str()) == Some("jsonl") {
        plain.set_extension("");
        format!("{}/", plain.to_string_lossy())
    } else {
        String::new()
    };
    // `prefix` ends in '/', so every transcript under that folder sorts from `prefix` up to the next byte
    // ('0'), which lets the query seek `lane_runs_transcript` instead of scanning every transcript per job.
    let prefix_end = match prefix.strip_suffix('/') {
        Some(folder) => format!("{folder}0"),
        None => String::new(),
    };
    conn.prepare_cached(
        "WITH RECURSIVE tree(lane, session_id) AS ( \
           SELECT l.lane, l.session_id FROM lane_runs l CROSS JOIN lane_runs o \
             WHERE o.lane = ?1 AND (l.lane = ?1 OR (?2 <> '' AND l.transcript >= ?2 AND l.transcript < ?3)) \
           UNION SELECT c.lane, c.session_id FROM tree t JOIN lane_runs c ON c.parent IN (t.lane, t.session_id)) \
         SELECT l.lane, l.session_id, COALESCE(l.transcript, ''), l.seat, l.models, l.model, l.thinking, l.model_calls, \
           l.total_tokens, l.cost_nano \
         FROM tree CROSS JOIN lane_runs l ON l.lane = tree.lane ORDER BY l.lane <> ?1, l.started_ms, l.lane",
    )?
    .query_map(params![lane, prefix, prefix_end], |row| {
        let (models, model): (Option<String>, Option<String>) = (row.get(4)?, row.get(5)?);
        let thinking: Option<String> = row.get(6)?;
        Ok(TreeLane {
            lane: row.get(0)?,
            session_id: row.get(1)?,
            transcript: row.get(2)?,
            seat: row.get(3)?,
            model: served_model(models.as_deref(), model.as_deref()),
            level: one_of(thinking.as_deref().unwrap_or_default().split(", ")),
            model_calls: row.get(7)?,
            total_tokens: row.get(8)?,
            cost_nano: row.get(9)?,
        })
    })?
    .collect()
}

/// The one distinct value of `values`, `mixed` for several and `None` for none.
fn one_of<'a>(values: impl Iterator<Item = &'a str>) -> Option<String> {
    let distinct: BTreeSet<&str> = values.filter(|value| !value.is_empty()).collect();
    match distinct.len() {
        0 | 1 => distinct.first().map(|value| (*value).to_owned()),
        _ => Some(MIXED.to_owned()),
    }
}

/// The model that answered a lane's calls: `models` is `<id> <calls>, <id> <calls>`, and `model` stands where a row
/// has no such list.
fn served_model(models: Option<&str>, model: Option<&str>) -> Option<String> {
    let listed = models.filter(|models| !models.is_empty()).map(|models| {
        one_of(models.split(", ").map(|part| match part.rsplit_once(' ') {
            Some((id, calls)) if calls.bytes().all(|byte| byte.is_ascii_digit()) => id,
            _ => part,
        }))
    });
    listed.unwrap_or_else(|| one_of(model.into_iter()))
}

/// Runs `read` over the entries the lane of `transcript` wrote itself. `None` when the file is gone or unreadable.
fn read_own<T>(transcript: &str, read: impl FnOnce(&[&SessionEntry]) -> T) -> Option<T> {
    let path = resolve_transcript(Path::new(transcript))?;
    let manager = SessionManager::open_read_only_lenient(&path).ok()?;
    let cows = manager.entries().ok()?;
    let entries: Vec<&SessionEntry> = cows.iter().map(|entry| &**entry).collect();
    Some(read(own_entries(&entries, manager.header().inherited_event_count)))
}

/// Whether `dir` is a lane's own worktree, the one kind of folder `repo_name` names no repo for.
fn is_lane_worktree(dir: &Path) -> bool {
    dir.file_name().is_some() && dir.to_str().is_some_and(|dir| repo_name(dir).is_none())
}

/// Where `path` lies in its project, or `None` for a file of no project. A relative path is under the lane's cwd.
fn project_file(path: &str, repos: &[PathBuf]) -> Option<String> {
    if path.contains("://") {
        return None;
    }
    let path = expand_path(path).ok()?;
    let within = if path.is_relative() {
        path.as_path()
    } else {
        let root = path
            .ancestors()
            .find(|dir| is_lane_worktree(dir))
            .or_else(|| repos.iter().map(PathBuf::as_path).find(|repo| path.starts_with(repo)))?;
        path.strip_prefix(root).ok()?
    };
    Some(within.strip_prefix(".").unwrap_or(within).to_string_lossy().into_owned())
}

/// What a lane's own transcript shows it did.
struct Work {
    /// The project files its successful edit and write calls named.
    files: BTreeSet<String>,
    /// Whether it ran a shell or code cell, which can change a file with no edit call.
    shell: bool,
    brief: String,
}

fn work_of(transcript: &str, repos: &[PathBuf]) -> Option<Work> {
    let mut work = read_own(transcript, |own| {
        let mut written = WrittenPaths::default();
        let mut shell = false;
        for entry in own {
            let SessionEntry::Message(entry) = entry else { continue };
            match &entry.message {
                Message::Assistant(reply) => {
                    for block in &reply.content {
                        let AssistantContent::ToolCall(call) = block else { continue };
                        written.started(&call.id, &call.name, &call.arguments);
                        shell |= [names::BASH, names::EVAL].iter().any(|tool| tool.as_str() == call.name);
                    }
                }
                Message::ToolResult(result) => {
                    written.finished(&result.tool_call_id, result.duration_ms, result.is_error, result.details.as_ref());
                }
                _ => {}
            }
        }
        let files = written.paths().iter().filter_map(|path| project_file(path, repos)).collect();
        Work { files, shell, brief: first_user_text(own) }
    })?;
    // A file git ignores (notes, a local vault) is not the project's.
    if !work.files.is_empty()
        && let Some(repo) = repos.iter().find(|repo| repo.is_dir())
    {
        let listed: String = work.files.iter().map(|file| format!("{file}\n")).collect();
        if let Ok((true, ignored)) = git_run(repo, &["check-ignore", "--stdin"], &listed) {
            for file in ignored.lines() {
                work.files.remove(file);
            }
        }
    }
    Some(work)
}

/// One review of the job: a reviewer lane the job itself started.
struct Review {
    run_id: i64,
    started_ms: i64,
    head: Option<String>,
    range: Option<String>,
    brief: String,
    model: Option<String>,
    level: Option<String>,
    transcript: String,
    /// `Err` says why the review decided nothing.
    passed: Result<bool, &'static str>,
}

/// The review runs of the job `lane`: those of the reviewer lanes it started, and those whose head is the commit of its
/// `ready_sha` or of its `head` (`head_identity`). A run that both rules match is listed once (`found` is a UNION).
const REVIEWS_OF_JOB: &str = concat!(
    "WITH j AS (SELECT lane, session_id, ready_sha, head FROM lane_runs WHERE lane = ?1), \
     found(id) AS (\
       SELECT r.id FROM j JOIN lane_runs c ON c.parent IN (j.lane, j.session_id) JOIN review_runs r ON r.run_key = c.lane \
       UNION SELECT r.id FROM j JOIN review_runs r ON ",
    super::head_identity::sha_key_range!("r.head_sha", "j.ready_sha"), " AND ",
    "(r.run_key LIKE 'history/%') = (j.lane LIKE 'history/%') AND ",
    super::head_identity::same_commit!("r.head_sha", "j.ready_sha"),
    " UNION SELECT r.id FROM j JOIN review_runs r ON ",
    super::head_identity::sha_key_range!("r.head_sha", "j.head"), " AND ",
    "(r.run_key LIKE 'history/%') = (j.lane LIKE 'history/%') AND ",
    super::head_identity::same_commit!("r.head_sha", "j.head"),
    ") SELECT r.id, COALESCE(r.started_ms, c.started_ms, 0), r.head_sha, r.repo_range, COALESCE(b.text, ''), r.models, r.model, \
       r.thinking, COALESCE(c.transcript, ''), r.state, r.overall_correctness, r.verdict_line \
     FROM found JOIN review_runs r ON r.id = found.id \
     LEFT JOIN lane_runs c ON c.lane = r.run_key \
     LEFT JOIN review_briefs b ON b.sha256 = r.brief_sha256 ORDER BY 2, r.id",
);

fn reviews_of(conn: &Connection, lane: &str) -> rusqlite::Result<Vec<Review>> {
    conn.prepare_cached(REVIEWS_OF_JOB)?
    .query_map(params![lane], |row| {
        let (models, model): (Option<String>, Option<String>) = (row.get(5)?, row.get(6)?);
        let (thinking, state): (Option<String>, Option<String>) = (row.get(7)?, row.get(9)?);
        let (overall, line): (Option<String>, Option<String>) = (row.get(10)?, row.get(11)?);
        let head: Option<String> = row.get(2)?;
        Ok(Review {
            run_id: row.get(0)?,
            started_ms: row.get(1)?,
            head: head.filter(|head| head.len() >= 7 && is_abbrev_hex_sha(head)),
            range: row.get(3)?,
            brief: row.get(4)?,
            model: served_model(models.as_deref(), model.as_deref()),
            level: one_of(thinking.as_deref().unwrap_or_default().split(", ")),
            transcript: row.get(8)?,
            passed: review_passed(state.as_deref(), overall.as_deref(), line.as_deref()),
        })
    })?
    .collect()
}

/// Whether a review passed its head, from the correctness it yielded and the verdict line of its report. The two must
/// agree where both are there.
fn review_passed(state: Option<&str>, overall: Option<&str>, line: Option<&str>) -> Result<bool, &'static str> {
    match state {
        Some("running") => return Err("review_running"),
        Some("cancelled") => return Err("review_cancelled"),
        Some("budget") => return Err("review_budget"),
        _ => {}
    }
    let word = line.map(|line| {
        verdict_of_recorded(line).unwrap_or_else(|| {
            let first = line.split_whitespace().next().unwrap_or_default();
            first.trim_matches(|c: char| !c.is_alphanumeric()).to_uppercase()
        })
    });
    let from_line = match word.as_deref() {
        Some("PASS") => Some(true),
        Some("FAIL" | "FINDINGS") => Some(false),
        _ => None,
    };
    let from_yield = match overall {
        Some("correct") => Some(true),
        Some("incorrect") => Some(false),
        _ => None,
    };
    match (from_yield, from_line) {
        (Some(one), Some(other)) if one != other => Err("verdict_conflict"),
        (Some(passed), _) | (None, Some(passed)) => Ok(passed),
        (None, None) if word.as_deref() == Some("BLOCKED") => Err("review_blocked"),
        (None, None) => Err("no_verdict"),
    }
}

/// The decisive reviews in rounds: reviewers started together judge the same head.
fn rounds_of(reviews: &[Review]) -> Vec<Vec<&Review>> {
    let mut rounds: Vec<Vec<&Review>> = Vec::new();
    for review in reviews.iter().filter(|review| review.passed.is_ok()) {
        match rounds.last_mut() {
            Some(round) if review.started_ms - round[0].started_ms <= ROUND_MS => round.push(review),
            _ => rounds.push(vec![review]),
        }
    }
    rounds
}

/// The size of a change, as git counts it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Diff {
    files: i64,
    added: i64,
    removed: i64,
}

impl Diff {
    fn band(self) -> &'static str {
        match self.added + self.removed {
            ..50 => "<50",
            50..400 => "50-399",
            _ => "400+",
        }
    }
}

/// The sum of the numstat lines in `text`: `None` when there are none, `Err` when one is a binary file's.
fn numstat_of(text: &str) -> Option<Result<Diff, &'static str>> {
    let Ok(numstat) = pattern(&NUMSTAT) else { return Some(Err("invalid_pattern")) };
    let mut sum: Option<Diff> = None;
    for line in numstat.captures_iter(text) {
        let (Ok(added), Ok(removed)) = (line[1].parse::<i64>(), line[2].parse::<i64>()) else {
            return Some(Err("binary_diff"));
        };
        let diff = sum.get_or_insert(Diff { files: 0, added: 0, removed: 0 });
        diff.files += 1;
        diff.added += added;
        diff.removed += removed;
    }
    sum.map(Ok)
}

/// What `range` changes in `repo`.
fn diff_of(repo: &Path, range: &str) -> Result<Diff, &'static str> {
    match git_run(repo, &["diff", "--numstat", range], "") {
        Ok((true, listed)) => numstat_of(&listed).unwrap_or(Ok(Diff { files: 0, added: 0, removed: 0 })),
        _ => Err("size_unknown"),
    }
}

/// The first of `repos` that holds the commit `sha` names, and its full id.
fn repo_holding<'a>(repos: &'a [PathBuf], sha: &str) -> Option<(&'a Path, String)> {
    let shas = BTreeSet::from([sha]);
    repos.iter().find_map(|repo| Some((repo.as_path(), commit_ids(repo, &shas).ok()?.remove(sha)?)))
}

/// The range from where `head` left the trunk, as the trunk stood at `at_ms`, to `head`. A head that landed since is
/// still compared with the trunk it was written on.
fn range_from_trunk(repo: &Path, trunk: Option<&str>, at_ms: i64, head: &str) -> Option<String> {
    let before = format!("--before={}", at_ms / 1000);
    let (_, tip) = git_run(repo, &["rev-list", "-1", "--first-parent", &before, trunk?], "").ok()?;
    let tip = tip.trim();
    (!tip.is_empty()).then(|| format!("{tip}...{head}"))
}

/// Whether two shas, either of them short, name the same commit.
fn same_sha(one: &str, other: &str) -> bool {
    one.starts_with(other) || other.starts_with(one)
}

/// The size of the change `review` read, and how it is known. The ways are tried in this order, each one measured
/// against reviews whose range or count is on record: the stored range; a range or base commit its brief names;
/// the count in the reviewer's own tool output; the brief's `<trunk>...HEAD`; the brief's `git show <head>`.
fn reviewed_diff(
    review: &Review,
    repos: &[PathBuf],
    trunk: Option<&str>,
    handed: Option<&str>,
    handed_ms: Option<i64>,
) -> Result<(Diff, &'static str), &'static str> {
    let brief = review.brief.as_str();
    let held = review.head.as_deref().and_then(|head| repo_holding(repos, head));
    let is_head = |named: &str| named == "HEAD" || review.head.as_deref().is_some_and(|head| same_sha(named, head));
    let mut reason = if review.head.is_some() && held.is_none() { "size_unknown" } else { "no_range" };
    // A brief's evidence or acceptance text can name an older base or a wider range than the change, and the
    // stored range comes from that brief. When the review judged the commit the job handed over, the change from
    // the trunk bounds it.
    let bounded = |repo: &Path, head: &str, diff: Diff| {
        let bound = handed
            .filter(|handed| !handed.is_empty() && same_sha(handed, head))
            .zip(trunk)
            .zip(handed_ms)
            .and_then(|((_, trunk), ms)| range_from_trunk(repo, Some(trunk), ms, head))
            .and_then(|trunk| diff_of(repo, &trunk).ok())?;
        ((bound.added + bound.removed, bound.files) < (diff.added + diff.removed, diff.files))
            .then_some((bound, "bounded by handed commit"))
    };
    if let Some(range) = review.range.as_deref()
        && let Some((repo, range_head)) = range.rsplit("..").next().and_then(|head| repo_holding(repos, head))
    {
        match diff_of(repo, range) {
            Ok(diff) => {
                let head = held.as_ref().map_or(range_head.as_str(), |(_, head)| head.as_str());
                return Ok(bounded(repo, head, diff).unwrap_or((diff, "range stored")));
            }
            Err(why) => reason = why,
        }
    }
    if let Some((repo, head)) = &held {
        let range_re = pattern(&RANGE)?;
        let base_re = pattern(&BASE)?;
        let pair_re = pattern(&GIT_DIFF_PAIR)?;
        let range = range_re
            .captures_iter(brief)
            .find(|found| is_head(&found[3]))
            .map(|found| format!("{}{}{head}", &found[1], &found[2]))
            .or_else(|| base_re.captures_iter(brief).find(|found| !is_head(&found[1])).map(|found| format!("{}...{head}", &found[1])))
            .or_else(|| pair_re.captures_iter(brief).find(|found| is_head(&found[2])).map(|found| format!("{}..{head}", &found[1])));
        if let Some(range) = range {
            match diff_of(repo, &range) {
                Ok(diff) => return Ok(bounded(repo, head, diff).unwrap_or((diff, "range in brief"))),
                Err(why) => reason = why,
            }
        }
    }
    if let Some(diff) = counted_by_reviewer(&review.transcript)? {
        return Ok((diff, "reviewer's own count"));
    }
    let Some((repo, head)) = &held else { return Err(reason) };
    let from_trunk = trunk.is_some_and(|trunk| {
        let named = format!("{trunk}...");
        brief.match_indices(&named).any(|(at, _)| {
            let end = brief[at + named.len()..].split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default();
            end == "HEAD" || (end.len() >= 7 && is_head(end))
        })
    });
    let (range, basis) = if from_trunk {
        (range_from_trunk(repo, trunk, review.started_ms, head), "told to compare with main")
    } else if pattern(&SHOW)?.captures_iter(brief).any(|found| is_head(&found[1])) {
        (Some(format!("{head}^..{head}")), "told to look at one commit")
    } else {
        return Err(reason);
    };
    diff_of(repo, &range.ok_or("size_unknown")?).map(|diff| (diff, basis))
}

/// The size a reviewer's own `git diff --stat` or `--numstat` printed. `None` when it printed none, or several that
/// differ, since nothing says which one is the change it judged.
fn counted_by_reviewer(transcript: &str) -> Result<Option<Diff>, &'static str> {
    let Some(counts) = read_own(transcript, |own| -> Result<BTreeSet<Diff>, &'static str> {
        let mut counts = BTreeSet::new();
        for entry in own {
            let SessionEntry::Message(entry) = entry else { continue };
            let Message::ToolResult(result) = &entry.message else { continue };
            for block in &result.content {
                let UserContent::Text(block) = block else { continue };
                for line in pattern(&CHANGED)?.captures_iter(&block.text) {
                    let count = |at: usize| line.get(at).and_then(|found| found.as_str().parse().ok()).unwrap_or(0);
                    counts.insert(Diff { files: count(1), added: count(2), removed: count(3) });
                }
                match numstat_of(&block.text) {
                    Some(Ok(diff)) => {
                        counts.insert(diff);
                    }
                    Some(Err("invalid_pattern")) => return Err("invalid_pattern"),
                    Some(Err(_)) | None => {}
                }
            }
        }
        Ok(counts)
    }) else {
        return Ok(None);
    };
    let counts = counts?;
    if counts.len() == 1 { Ok(counts.first().copied()) } else { Ok(None) }
}

/// The tokens and list price of one lane's calls.
struct Spend {
    tokens: Option<i64>,
    cost_nano: Option<i64>,
    /// Calls with no list price. `None` when the metrics index does not hold the lane's calls.
    unpriced: Option<i64>,
}

/// One session's calls. `copied` rows are a child's calls in its parent's journal, which the child's session has too.
const CALLS_OF_SESSION: &str = "SELECT COUNT(*), COALESCE(SUM(total_tokens), 0), SUM(cost_nano), \
    COALESCE(SUM(cost_nano IS NULL), 0) FROM metrics.call WHERE session_id = ?1 AND copied = 0";

/// The spend of `lane` from the metrics index, or from its `lane_runs` row while the index is behind the transcript.
fn spend_of(conn: &Connection, lane: &TreeLane, priced: bool) -> rusqlite::Result<Spend> {
    // An older run's session id is made up here, so no call is filed under it and no call would read as 0 tokens.
    if priced && !lane.lane.starts_with("history/") && let Some(model_calls) = lane.model_calls {
        let (calls, tokens, cost_nano, unpriced) = conn
            .prepare_cached(CALLS_OF_SESSION)?
            .query_row(params![lane.session_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
        if calls >= model_calls {
            return Ok(Spend { tokens: Some(tokens), cost_nano: Some(cost_nano).flatten(), unpriced: Some(unpriced) });
        }
    }
    Ok(Spend {
        tokens: lane.total_tokens,
        cost_nano: lane.cost_nano.filter(|cost| *cost != 0 || lane.model_calls == Some(0)),
        unpriced: None,
    })
}

/// What an earlier label of the job already established from files and commits that may since be gone.
#[derive(Default)]
struct EarlierLabels {
    project: Option<String>,
    review_head: Option<String>,
    review: Option<Diff>,
    size_basis: Option<String>,
    review_findings: Option<String>,
    handed_head: Option<String>,
    handed: Option<Diff>,
    own_unpriced_calls: Option<i64>,
    tree_unpriced_calls: Option<i64>,
    writing: Option<Writing>,
}

fn earlier_labels(conn: &Connection, lane: &str) -> rusqlite::Result<EarlierLabels> {
    let diff = |files: Option<i64>, added: Option<i64>, removed: Option<i64>| {
        Some(Diff { files: files?, added: added?, removed: removed? })
    };
    let stored = conn
        .query_row(
            "SELECT project, review_head, review_files, review_added, review_removed, size_basis, review_findings, handed_head, \
               handed_files, handed_added, handed_removed, owner_edited, writer_mode, writer_model, writer_level, \
               helper_writer_model, writers, own_unpriced_calls, tree_unpriced_calls FROM lane_results WHERE lane = ?1",
            params![lane],
            |row| {
                let owner_edited: Option<String> = row.get(11)?;
                let writing = match owner_edited {
                    Some(owner_edited) => Some(Writing {
                        owner_edited,
                        mode: row.get(12)?,
                        model: row.get(13)?,
                        level: row.get(14)?,
                        helper_model: row.get(15)?,
                        writers: row.get(16)?,
                    }),
                    None => None,
                };
                Ok(EarlierLabels {
                    project: row.get(0)?,
                    review_head: row.get(1)?,
                    review: diff(row.get(2)?, row.get(3)?, row.get(4)?),
                    size_basis: row.get(5)?,
                    review_findings: row.get(6)?,
                    handed_head: row.get(7)?,
                    handed: diff(row.get(8)?, row.get(9)?, row.get(10)?),
                    own_unpriced_calls: row.get(17)?,
                    tree_unpriced_calls: row.get(18)?,
                    writing,
                })
            },
        )
        .optional()?;
    Ok(stored.unwrap_or_default())
}

/// Who wrote the job's files.
struct Writing {
    owner_edited: String,
    mode: Option<String>,
    model: Option<String>,
    level: Option<String>,
    helper_model: Option<String>,
    writers: Option<String>,
}

/// Who wrote, from the lanes of `tree` (the owner first) whose own edits named a project file. Child lanes, a role or a
/// READY report prove nothing here.
fn writing_of(owner: Option<&Work>, writers: &[(&TreeLane, &Work)], owner_lane: &str) -> Writing {
    let owner_wrote = writers.iter().any(|(lane, _)| lane.lane == owner_lane);
    let helpers: Vec<&TreeLane> = writers.iter().map(|(lane, _)| *lane).filter(|lane| lane.lane != owner_lane).collect();
    let owner_edited = match owner {
        _ if owner_wrote => "yes",
        Some(work) if !work.shell => "no",
        _ => "not known",
    };
    let mode = match (owner_wrote, helpers.is_empty()) {
        (true, true) => "self",
        (true, false) => "both",
        (false, false) => "helpers",
        (false, true) => "unknown",
    };
    let listed: Vec<serde_json::Value> = writers
        .iter()
        .map(|(lane, _)| serde_json::json!({ "lane": lane.lane, "seat": lane.seat, "model": lane.model, "level": lane.level }))
        .collect();
    Writing {
        owner_edited: owner_edited.to_owned(),
        mode: Some(mode.to_owned()),
        model: one_of(writers.iter().filter_map(|(lane, _)| lane.model.as_deref())),
        level: one_of(writers.iter().filter_map(|(lane, _)| lane.level.as_deref())),
        helper_model: one_of(helpers.iter().filter_map(|lane| lane.model.as_deref())),
        writers: Some(serde_json::Value::from(listed).to_string()),
    }
}

/// The findings of the reviews `round`, each with the lane that wrote the file it names when the record says which: the
/// job has one writer, or only one of them edited that file.
fn findings_of(
    conn: &Connection,
    round: &[&Review],
    writers: &[(&TreeLane, &Work)],
    repos: &[PathBuf],
) -> rusqlite::Result<String> {
    let mut statement =
        conn.prepare_cached("SELECT file_path, line_start, priority FROM review_findings WHERE run_id = ?1 ORDER BY ordinal")?;
    let mut findings: Vec<serde_json::Value> = Vec::new();
    for review in round {
        let mut rows = statement.query(params![review.run_id])?;
        while let Some(row) = rows.next()? {
            let (path, line, priority): (Option<String>, Option<i64>, Option<String>) = (row.get(0)?, row.get(1)?, row.get(2)?);
            let file = path.as_deref().and_then(|path| project_file(path, repos)).or(path);
            let touched: Vec<&TreeLane> = writers
                .iter()
                .filter(|(_, work)| writers.len() == 1 || file.as_ref().is_some_and(|file| work.files.contains(file)))
                .map(|(lane, _)| *lane)
                .collect();
            let writer = match touched[..] {
                [only] => Some(only.lane.as_str()),
                _ => None,
            };
            findings.push(serde_json::json!({ "file": file, "line": line, "priority": priority, "writer": writer }));
        }
    }
    Ok(serde_json::Value::from(findings).to_string())
}

/// The lane that diagnosed the job's problem: the one diagnose lane under it or named in its brief. Several name none.
fn diagnosis_of(conn: &Connection, tree: &[TreeLane], brief: &str) -> anyhow::Result<Option<String>> {
    let diagnoses = |seat: Option<&str>| seat == Some(DIAGNOSE_SEAT);
    let mut found: BTreeSet<String> =
        tree[1..].iter().filter(|lane| diagnoses(lane.seat.as_deref())).map(|lane| lane.lane.clone()).collect();
    for named in pattern(&LANE_ID).map_err(|why| anyhow::anyhow!(why))?.find_iter(brief).map(|named| named.as_str()) {
        let seat: Option<Option<String>> = conn
            .prepare_cached("SELECT seat FROM lane_runs WHERE lane = ?1")?
            .query_row(params![named], |row| row.get(0))
            .optional()?;
        if diagnoses(seat.flatten().as_deref()) {
            found.insert(named.to_owned());
        }
    }
    Ok(if found.len() == 1 { found.pop_first() } else { None })
}

/// The name of the project the job worked on: its target repository, else the project its session folder is filed
/// under when that folder is one of `repos`. `None` when neither names a project; `label_job` then keeps an earlier
/// label, else leaves the project empty.
fn project_of(job: &Job, repos: &[PathBuf]) -> Option<String> {
    if let Some(name) = job.target_repo.as_deref().and_then(project_name) {
        return Some(name);
    }
    let workspace = slug(&job.workspace);
    let named = repos.iter().map(|repo| repo.to_string_lossy()).find(|repo| slug(repo) == workspace);
    named.and_then(|repo| project_name(&repo).or_else(|| repo_name(&repo)))
}

/// The name of the project `path` is a checkout of: a linked worktree names its main checkout's project, and a
/// checkout called `repo` or under a `worktrees` folder names the project folder that holds it. A lane's own
/// worktree whose main checkout is gone has no name here.
fn project_name(path: &str) -> Option<String> {
    let path = Path::new(path);
    let main = crate::claim_check::git_common_dir(path).and_then(|common| common.parent().map(Path::to_path_buf));
    let checkout = main.as_deref().unwrap_or(path);
    if main.is_none() && is_lane_worktree(path) {
        return None;
    }
    let name = checkout.file_name().and_then(|name| name.to_str())?;
    if name == "repo" {
        return checkout.parent().and_then(Path::file_name).and_then(|name| name.to_str()).map(str::to_owned);
    }
    if main.is_none()
        && let Some(worktrees) = path.ancestors().find(|dir| dir.file_name().is_some_and(|name| name == "worktrees"))
    {
        return worktrees.parent().and_then(Path::file_name).and_then(|name| name.to_str()).map(str::to_owned);
    }
    Some(name.to_owned())
}

/// The project of a run, named by the session folder its transcript is filed under (`--<cwd>--`) when that folder is
/// the checkout of one of `repos`. A folder that names no known checkout gives `None`: a folder slug is never a project.
fn folder_project(transcript: &str, repos: &[PathBuf]) -> Option<String> {
    let folder = transcript.split('/').find(|part| part.starts_with("--") && part.ends_with("--"))?;
    let named = repos.iter().map(|repo| repo.to_string_lossy()).find(|repo| slug(repo) == slug(folder))?;
    project_name(&named).or_else(|| repo_name(&named))
}

fn kind_of(job: &Job) -> Option<&'static str> {
    kind_in(&PLAYBOOK_KINDS, job.playbook.as_deref()).or_else(|| seat_kind_of(job))
}

/// The kind the seat alone gives the job, with no playbook named.
fn seat_kind_of(job: &Job) -> Option<&'static str> {
    kind_in(&SEAT_KINDS, job.seat.as_deref())
}

fn kind_in(table: &[(&str, &'static str)], key: Option<&str>) -> Option<&'static str> {
    table.iter().find(|(name, _)| Some(*name) == key).map(|(_, kind)| *kind)
}

/// Why the job failed: the recorded cause, else the one the rules name for its recorded class.
fn cause_of(job: &Job) -> Option<String> {
    if let Some(cause) = job.failure_cause.as_deref().filter(|cause| !cause.is_empty()) {
        return Some(cause.to_owned());
    }
    let class = job.failure_class.as_deref().filter(|class| !class.is_empty())?;
    let named = FAILURE_RULES.lines().find_map(|line| {
        let mut fields = line.split('\t');
        if fields.next() == Some("cause") && fields.nth(1) == Some(class) { fields.next() } else { None }
    });
    Some(named.unwrap_or(UNKNOWN_CAUSE).to_owned())
}

/// Whether something other than the model's work stopped the job: 1, 0, or `None` when that is not known. A job that
/// completed with no failure recorded was not stopped; one that did not complete has a cause nobody has recorded yet.
fn outside_of(completed: bool, cause: Option<&str>) -> Option<i64> {
    match cause {
        Some(cause) if OUTSIDE_CAUSES.contains(&cause) => Some(1),
        Some(cause) if OWN_CAUSES.contains(&cause) => Some(0),
        None if completed => Some(0),
        _ => None,
    }
}

/// Copies the usable hand-checked fields of the `labels.sqlite` at `labels` into the `lane_results` rows that still have
/// one of them NULL. Returns the rows the copy matched; a second run matches none.
pub fn copy_hand_labels(conn: &Connection, labels: &Path) -> anyhow::Result<usize> {
    let path = labels
        .to_str()
        .with_context(|| format!("{} is not UTF-8", labels.display()))?
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    // Attached read-only, as import_history does; detached and the temp table dropped on every path below.
    conn.execute("ATTACH DATABASE ?1 AS labels", params![format!("file:{path}?mode=ro")])
        .with_context(|| format!("cannot open labels file {}", labels.display()))?;
    let copied = copy_usable_labels(conn);
    let cleanup = conn.execute_batch("DROP TABLE IF EXISTS temp.labelled; DETACH DATABASE labels");
    let total = copied?;
    cleanup?;
    Ok(total)
}

/// Copies the usable hand-checked fields of `labels.sqlite` (attached as `labels`) into the `lane_results` rows that
/// still have one of them NULL. Only the three fields its `hand_check` view calls usable are copied; a value the row
/// already has is kept. Returns the rows the update matched.
fn copy_usable_labels(conn: &Connection) -> anyhow::Result<usize> {
    let usable: Vec<String> = conn
        .prepare("SELECT label FROM labels.hand_check WHERE usable = 1")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // The names are spliced into SQL, so only these three literal columns of lane_results are ever allowed.
    let fields: Vec<&str> = usable
        .iter()
        .map(String::as_str)
        .filter(|field| matches!(*field, "kind" | "first_verdict" | "helper_writer_model"))
        .collect();
    if fields.is_empty() {
        return Ok(0);
    }
    // One temp table of the usable columns for the labelled job lanes, indexed on the lane and its start, so the
    // update is a join rather than a scan of the labels table per row.
    let columns = fields
        .iter()
        .map(|field| format!("MAX({field}) AS {field}"))
        .collect::<Vec<_>>()
        .join(", ");
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS temp.labelled; \
         CREATE TEMP TABLE labelled AS SELECT lane, started_ms, {columns} FROM labels.jobs \
           WHERE lane IN (SELECT lane FROM lane_runs) GROUP BY lane, started_ms; \
         CREATE INDEX temp.labelled_lane ON labelled(lane, started_ms);"
    ))?;
    // The hand value of `field` for the row's lane, or NULL.
    let hand = |field: &str| {
        format!(
            "(SELECT l.{field} FROM temp.labelled l JOIN lane_runs r ON r.lane = l.lane AND r.started_ms = l.started_ms \
             WHERE l.lane = lane_results.lane AND l.{field} IS NOT NULL)"
        )
    };
    // A hand-checked kind replaces the kind the labeller derived, since the archive pass rewrites the derived one; the
    // other fields fill only where NULL.
    let sets = fields
        .iter()
        .map(|field| {
            if *field == "kind" {
                format!("kind = COALESCE({}, kind)", hand(*field))
            } else {
                format!("{field} = COALESCE({field}, {})", hand(*field))
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    // A row matches only when one of its NULL fields has a value in the labels file for the same job, so the count is
    // the rows the update changes, and a second run matches none.
    let nulls = fields
        .iter()
        .map(|field| {
            let lanes = format!(
                "lane_results.lane IN (SELECT l.lane FROM temp.labelled l \
                 JOIN lane_runs r ON r.lane = l.lane AND r.started_ms = l.started_ms WHERE l.{field} IS NOT NULL)"
            );
            if *field == "kind" {
                format!("({lanes} AND {hand} IS NOT NULL AND kind IS NOT {hand})", hand = hand(*field))
            } else {
                format!("({field} IS NULL AND {lanes})")
            }
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    Ok(conn.execute(
        &format!("UPDATE lane_results SET {sets} WHERE ({nulls}) AND lane IN (SELECT l.lane FROM temp.labelled l JOIN lane_runs r ON r.lane = l.lane AND r.started_ms = l.started_ms)"),
        [],
    )?)
}

/// Writes the labels of the job `lane` onto its `lane_results` row, and only those columns. Writes nothing for a lane
/// that is still running, made no model call or is a helper. `priced` says the metrics index is attached. Returns
/// whether `lane` is a finished lane that made a model call, a helper included.
fn label_job(conn: &Connection, lane: &str, inputs: &LabelInputs<'_>, priced: bool) -> anyhow::Result<bool> {
    let Some(job) = finished_job(conn, lane)? else { return Ok(false) };
    let parent_lead = match place_of(conn, job.parent.as_deref())? {
        Place::Top => None,
        Place::Under(lead) => Some(lead),
        Place::Helper => return Ok(true),
    };
    let stored = earlier_labels(conn, lane)?;
    let tree = tree_of(conn, lane)?;
    let Some(owner) = tree.first() else { return Ok(false) };
    let repos: Vec<PathBuf> = job
        .target_repo
        .iter()
        .filter(|repo| !repo.is_empty())
        .map(PathBuf::from)
        .chain(inputs.repos.iter().cloned())
        .collect();
    let mut reasons: BTreeSet<&str> = BTreeSet::new();

    let project = project_of(&job, inputs.repos)
        .or_else(|| folder_project(&owner.transcript, inputs.repos))
        .or(stored.project);
    if project.is_none() {
        reasons.insert("no_project");
    }
    let kind = kind_of(&job);
    let seat_kind = seat_kind_of(&job);
    if kind.is_none() {
        reasons.insert("no_kind_evidence");
    }
    if owner.model.is_none() {
        reasons.insert("single_model_unknown");
    }
    if owner.level.is_none() {
        reasons.insert("no_thinking_level");
    }

    // The owner's transcript is read whatever its seat: a lead or an analyst can edit too.
    let works: Vec<Option<Work>> = tree
        .iter()
        .enumerate()
        .map(|(at, lane)| {
            let writes = lane.made_calls() && lane.seat.as_deref().is_some_and(|seat| WRITING_SEATS.contains(&seat));
            if at == 0 || writes { work_of(&lane.transcript, &repos) } else { None }
        })
        .collect();
    let owner_work = works[0].as_ref();
    let writers: Vec<(&TreeLane, &Work)> = tree
        .iter()
        .zip(&works)
        .filter_map(|(lane, work)| Some((lane, work.as_ref().filter(|work| !work.files.is_empty())?)))
        .collect();
    if owner_work.is_none() {
        // Not `transcript_gone`: another machine or an archive disk may still hold a file this one lacks.
        let absent = resolve_transcript(Path::new(&owner.transcript)).is_none();
        reasons.insert(if absent { "transcript_not_checked" } else { "transcript_unreadable" });
    }
    // With its transcript gone, what was read from it while it was there stands.
    let kept = owner_work.is_none() && stored.writing.is_some();
    let writing = match stored.writing {
        Some(writing) if owner_work.is_none() => writing,
        _ => writing_of(owner_work, &writers, lane),
    };
    match writing.model.as_deref() {
        None => _ = reasons.insert("not_known"),
        Some(MIXED) => _ = reasons.insert("mixed_models"),
        Some(_) => {}
    }

    let reviews = reviews_of(conn, lane)?;
    let rounds = rounds_of(&reviews);
    // With no decisive review, the first one still names its reviewer and the head it was given.
    let first_round: Vec<&Review> = rounds.first().cloned().unwrap_or_else(|| reviews.first().into_iter().collect());
    let first = first_round.first().copied();
    let all = |round: &Vec<&Review>, passed: bool| round.iter().all(|review| review.passed == Ok(passed));
    let first_verdict = rounds.first().map(|round| match (all(round, true), all(round, false)) {
        (true, _) => "correct",
        (_, true) => "incorrect",
        _ => "split",
    });
    let rounds_to_pass = rounds.iter().position(|round| all(round, true)).map(|at| at as i64 + 1);
    if let Some(review) = first {
        if let Err(why) = review.passed {
            reasons.insert(why);
        } else if rounds_to_pass.is_none() {
            reasons.insert("no_pass");
        }
    } else {
        reasons.insert("no_review");
    }
    let mut handed = None;
    let mut handed_head = job.handed.clone();
    if stored.handed.is_some() && stored.handed_head == handed_head {
        handed = stored.handed;
    } else if let Some(sha) = job.handed.as_deref() {
        let range = repo_holding(&repos, sha)
            .and_then(|(repo, head)| Some((repo, range_from_trunk(repo, inputs.trunk, job.handed_ms?, &head)?)));
        match range.ok_or("size_unknown").and_then(|(repo, range)| diff_of(repo, &range)) {
            // A lane that made no commit keeps the commit it started on as its head.
            Ok(diff) if diff.files == 0 => {
                handed_head = None;
                reasons.insert("no_code");
            }
            Ok(diff) => handed = Some(diff),
            Err(why) => _ = reasons.insert(why),
        }
    } else {
        reasons.insert("no_code");
    }

    let review_head = first.and_then(|review| review.head.clone());
    let reviewed = match first {
        None => None,
        // A size once found stands for its head: the commit or the reviewer's transcript may since be gone.
        // A size taken from a range (stored or in the brief) is measured again, since that range may exceed the change itself.
        Some(_) if stored.review.is_some()
            && stored.review_head == review_head
            && !matches!(stored.size_basis.as_deref(), Some("range in brief" | "range stored")) =>
        {
            stored.review.zip(stored.size_basis)
        }
        Some(review) => match reviewed_diff(review, &repos, inputs.trunk, handed_head.as_deref(), job.handed_ms) {
            Ok((diff, basis)) => Some((diff, basis.to_owned())),
            // A repair that cannot recompute the size keeps the one stored for this head.
            Err(_) if stored.review.is_some() && stored.review_head == review_head => {
                stored.review.zip(stored.size_basis)
            }
            Err(why) => {
                reasons.insert(why);
                None
            }
        },
    };
    let (review_diff, size_basis) = reviewed.unzip();
    let review_findings = match first {
        None => None,
        Some(_) if kept && stored.review_findings.is_some() && stored.review_head == review_head => stored.review_findings,
        Some(_) => Some(findings_of(conn, &first_round, &writers, &repos)?),
    };

    // A job whose reviewed size is unknown is banded by the commit it handed over, and `size_basis` says which it is.
    let (size_band, size_basis) = match (review_diff, handed) {
        (Some(diff), _) => (Some(diff.band().to_owned()), size_basis),
        (None, Some(diff)) => (
            Some(diff.band().to_owned()),
            Some("handed commit".to_owned()),
        ),
        (None, None) => (None, size_basis),
    };

    let spends = tree.iter().map(|lane| spend_of(conn, lane, priced)).collect::<rusqlite::Result<Vec<_>>>()?;
    let own = &spends[0];
    // Calls pruned from the metrics index leave the unpriced count unknown; keep a marker written while they were there.
    let own_unpriced = own.unpriced.or(stored.own_unpriced_calls);
    let tree_unpriced = spends.iter().map(|spend| spend.unpriced).sum::<Option<i64>>().or(stored.tree_unpriced_calls);
    if spends.iter().any(|spend| spend.cost_nano.is_none()) {
        reasons.insert("not_recorded");
    }
    if tree_unpriced.is_none() {
        reasons.insert("cost_mismatch");
    }
    let mut helper_counts: BTreeMap<&str, u64> = BTreeMap::new();
    for helper in &tree[1..] {
        *helper_counts.entry(helper.seat.as_deref().unwrap_or("unknown")).or_default() += 1;
    }
    if job.agents_running.is_none() {
        reasons.insert("not_recorded");
    }
    let failure_cause = cause_of(&job);
    let outside = outside_of(job.completed, failure_cause.as_deref());
    if outside.is_none() {
        reasons.insert("outside_unknown");
    }
    if job.landed.is_none() {
        reasons.insert("no_landing");
    }
    let minutes = |ms: i64| ms as f64 / 60_000.0;
    // A brief names live lanes; an older run's brief names lanes of its own store, which no id here can reach.
    let brief = if lane.starts_with("history/") { "" } else { owner_work.map_or("", |work| work.brief.as_str()) };
    let diagnosis_lane = diagnosis_of(conn, &tree, brief)?;
    let reason = reasons.into_iter().collect::<Vec<_>>().join(";");

    let row: Vec<(&str, Value)> = vec![
        ("project", project.into()),
        ("role", job.seat.clone().into()),
        ("playbook", job.playbook.clone().into()),
        ("kind", kind.map(str::to_owned).into()),
        ("parent_lead", parent_lead.into()),
        ("experiment", job.experiment.into()),
        ("arm", job.arm.into()),
        ("diagnosis_lane", diagnosis_lane.into()),
        ("owner_model", owner.model.clone().into()),
        ("owner_level", owner.level.clone().into()),
        ("owner_edited", writing.owner_edited.into()),
        ("writer_mode", writing.mode.into()),
        ("writer_model", writing.model.into()),
        ("writer_level", writing.level.into()),
        ("helper_writer_model", writing.helper_model.into()),
        ("writers", writing.writers.into()),
        ("reviewer_model", first.and_then(|review| review.model.clone()).into()),
        ("reviewer_level", first.and_then(|review| review.level.clone()).into()),
        ("review_head", review_head.into()),
        ("review_range", first.and_then(|review| review.range.clone()).into()),
        ("first_verdict", first_verdict.map(str::to_owned).into()),
        ("rounds_to_pass", rounds_to_pass.into()),
        ("review_findings", review_findings.into()),
        ("review_files", review_diff.map(|diff| diff.files).into()),
        ("review_added", review_diff.map(|diff| diff.added).into()),
        ("review_removed", review_diff.map(|diff| diff.removed).into()),
        ("size_basis", size_basis.into()),
        ("size_band", size_band.into()),
        ("handed_head", handed_head.into()),
        ("handed_files", handed.map(|diff| diff.files).into()),
        ("handed_added", handed.map(|diff| diff.added).into()),
        ("handed_removed", handed.map(|diff| diff.removed).into()),
        ("own_tokens", own.tokens.into()),
        ("tree_tokens", spends.iter().map(|spend| spend.tokens).sum::<Option<i64>>().into()),
        ("own_cost_nano", own.cost_nano.into()),
        (
            "tree_cost_nano",
            spends.iter().filter_map(|spend| spend.cost_nano).reduce(|sum, cost| sum + cost).into(),
        ),
        ("own_unpriced_calls", own_unpriced.into()),
        ("tree_unpriced_calls", tree_unpriced.into()),
        ("wall_min", job.wall_ms.map(minutes).into()),
        ("model_min", job.model_time_ms.map(minutes).into()),
        ("tool_min", job.tool_time_ms.map(minutes).into()),
        ("helper_counts", serde_json::json!(helper_counts).to_string().into()),
        ("agents_running_at_start", job.agents_running.into()),
        ("build_sha", job.build_sha.into()),
        ("seat_text_sha", job.seat_text_sha.into()),
        ("landed", job.landed.into()),
        ("landed_sha", job.landed_sha.unwrap_or_default().into()),
        ("first_main_ms", job.landed_at_ms.into()),
        ("failure_class", job.failure_class.into()),
        ("failure_cause", failure_cause.into()),
        ("outside", outside.into()),
        ("reason", reason.into()),
    ];
    let names: Vec<&str> = row.iter().map(|(name, _)| *name).collect();
    let slots: Vec<String> = (2..=names.len() + 1).map(|at| format!("?{at}")).collect();
    // The seat-only kind is the last bound parameter, after the row's own values.
    let seat_at = names.len() + 2;
    // A landing whose time is not known yet (`first_main_ms` NULL) keeps the time the fill wrote; a row with no landing
    // clears it.
    let sets: Vec<String> = names
        .iter()
        .map(|name| match *name {
            // The landing (sha and time) is replaced together while the row is unchecked; once the fill has checked it,
            // both stay as the fill left them.
            "first_main_ms" => "first_main_ms = CASE WHEN lane_results.checked_ms IS NOT NULL AND COALESCE(lane_results.landed_sha, '') <> '' THEN lane_results.first_main_ms WHEN excluded.landed_sha = '' THEN NULL \
                WHEN excluded.landed_sha = COALESCE(lane_results.landed_sha, '') THEN COALESCE(lane_results.first_main_ms, excluded.first_main_ms) \
                ELSE excluded.first_main_ms END".to_owned(),
            "landed_sha" => "landed_sha = CASE WHEN lane_results.checked_ms IS NOT NULL AND COALESCE(lane_results.landed_sha, '') <> '' THEN lane_results.landed_sha \
                ELSE excluded.landed_sha END".to_owned(),
            // A stored kind is the seat's fallback only when no playbook was named (the old `.md` rows); the derived kind
            // replaces that one and nothing else. Any other stored kind is hand-checked or derived, so it stays on a rerun.
            // A job with no derivable kind keeps the stored one. helper_writer_model stays out: the archive pass repairs it
            // (the `mixed` rows), so it is overwritten.
            "kind" => format!("kind = CASE WHEN lane_results.kind IS NULL OR lane_results.kind = ?{seat_at} THEN COALESCE(excluded.kind, lane_results.kind) ELSE lane_results.kind END"),
            "first_verdict" => format!("{name} = COALESCE(lane_results.{name}, excluded.{name})"),
            _ => format!("{name} = excluded.{name}"),
        })
        .collect();
    conn.execute(
        &format!(
            "INSERT INTO lane_results (lane, {}) VALUES (?1, {}) ON CONFLICT(lane) DO UPDATE SET {}",
            names.join(", "),
            slots.join(", "),
            sets.join(", ")
        ),
        params_from_iter(
            std::iter::once(Value::from(lane.to_owned()))
                .chain(row.into_iter().map(|(_, value)| value))
                .chain(std::iter::once(Value::from(seat_kind.map(str::to_owned)))),
        ),
    )?;
    Ok(true)
}

