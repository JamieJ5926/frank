//! Lane runs and reviews from before this store began, taken in from a history file.
//! `frank sessions import-history` drives it.
//!
//! They sit in tables of their own. `lane_runs` keys on the lane id alone and an older lane number can name
//! a live lane, and an archive pass rewrites and deletes rows in `lane_runs` and `review_runs`. No pass
//! touches the tables here.

use std::path::Path;

use anyhow::Context as _;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

/// The columns of `lane_runs` and `review_runs`, those `open` adds to an older archive included, plus `origin`
/// and `parent_basis`. A fact an older run did not record stays NULL, so only the columns of the key are NOT
/// NULL. `id` is the history file's own number: two files can use the same one, so it is not a key.
pub(super) const DDL: &str = "
CREATE TABLE IF NOT EXISTS history_lane_runs (
  lane TEXT NOT NULL, session_id TEXT, transcript TEXT, source TEXT NOT NULL, workspace TEXT,
  label TEXT, parent TEXT, depth INTEGER, seat TEXT,
  playbook TEXT, unit TEXT, branch TEXT, model TEXT,
  model_calls INTEGER, models TEXT, thinking TEXT,
  planner_children INTEGER, reviewer_children INTEGER, other_children INTEGER, child_states TEXT,
  tool_calls INTEGER, tool_time_ms INTEGER, tool_time TEXT, model_time_ms INTEGER, wall_ms INTEGER,
  input_tokens INTEGER, output_tokens INTEGER, cached_tokens INTEGER, total_tokens INTEGER,
  cost_nano INTEGER, rule_violations TEXT,
  state TEXT, error TEXT, ready_sha TEXT, ready_at_ms INTEGER,
  landed INTEGER, landed_sha TEXT, landed_at_ms INTEGER,
  updated_at_ms INTEGER, issue INTEGER, started_ms INTEGER NOT NULL, queued_at_ms INTEGER, cost_source TEXT, profile TEXT,
  build_sha TEXT, seat_text_sha TEXT, head TEXT, seat_write INTEGER,
  report_routine INTEGER, report TEXT, pr_url TEXT, delivered_by TEXT, pushed_to TEXT,
  outcome_basis TEXT, outcome TEXT, accepted_yield TEXT,
  child_wait_s INTEGER, slot_wait_s INTEGER, load_wait_s INTEGER, gate_s INTEGER, idle_s INTEGER,
  job_wait_s INTEGER, failure_class TEXT, failure_cause TEXT,
  ask INTEGER, ask_checked INTEGER, report_blocked INTEGER, outcome_rule INTEGER, claimed_head TEXT,
  outcome_check TEXT, tool_indexed INTEGER, deliverable_kind TEXT, target_repo TEXT, land_status TEXT,
  gate_status TEXT, gated_sha TEXT, worktree_dirty INTEGER, commits_ahead INTEGER,
  review_passes INTEGER, review_fails INTEGER, settle_reason TEXT,
  origin TEXT, parent_basis TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS history_lane_runs_key ON history_lane_runs (source, lane, started_ms);
CREATE TABLE IF NOT EXISTS history_review_runs (
  id INTEGER, run_key TEXT NOT NULL, source TEXT NOT NULL, lane TEXT, label TEXT,
  parent_unit TEXT, repo_range TEXT, brief_sha256 TEXT, role_sha256 TEXT, seat TEXT, model TEXT,
  models TEXT, thinking TEXT, model_calls INTEGER, tool_calls INTEGER, total_tokens INTEGER,
  cost_nano INTEGER, minutes REAL, state TEXT, started_ms INTEGER NOT NULL, verdict_line TEXT,
  overall_correctness TEXT, findings_count INTEGER, transcript_size INTEGER,
  head_sha TEXT, head_revision INTEGER,
  origin TEXT, parent_basis TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS history_review_runs_key ON history_review_runs (source, run_key, started_ms);
";

/// One table's import: the rows the history file holds, and how many of them the store did not have.
#[derive(Debug, Clone, Copy)]
pub struct Imported {
    pub read: i64,
    pub inserted: usize,
}

/// What one `import_history` run did.
#[derive(Debug, Clone, Copy)]
pub struct HistoryImport {
    pub lane_runs: Imported,
    pub review_runs: Imported,
}

/// Copies `lane_runs` and `review_runs` of the history file at `file` into `history_lane_runs` and
/// `history_review_runs`, in one transaction. `conn` is the store `session_archive::open` opened. The file is
/// attached read-only, and only for the copy. A row the store already has is skipped, so a second run
/// inserts none.
pub fn import_history(conn: &Connection, file: &Path) -> anyhow::Result<HistoryImport> {
    let path = file
        .to_str()
        .with_context(|| format!("{} is not UTF-8", file.display()))?;
    // The characters SQLite reads as syntax in a `file:` name.
    let path = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    conn.execute(
        "ATTACH DATABASE ?1 AS history",
        params![format!("file:{path}?mode=ro")],
    )
    .with_context(|| format!("cannot open history file {}", file.display()))?;
    let copied = (|| -> anyhow::Result<HistoryImport> {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let imported = HistoryImport {
            lane_runs: import_table(&tx, "lane_runs")?,
            review_runs: import_table(&tx, "review_runs")?,
        };
        tx.commit()?;
        Ok(imported)
    })();
    let detached = conn.execute_batch("DETACH DATABASE history");
    let imported = copied.with_context(|| format!("cannot import {}", file.display()))?;
    detached.with_context(|| format!("cannot detach {}", file.display()))?;
    Ok(imported)
}

/// Copies one table of the attached history file over the columns both sides have. A NOT NULL column is part
/// of the key, so it is always asked for: a file without it is an error, not a copy that skips every row.
fn import_table(tx: &Transaction<'_>, table: &str) -> anyhow::Result<Imported> {
    let read = tx.query_row(
        &format!("SELECT COUNT(*) FROM history.{table}"),
        [],
        |row| row.get(0),
    )?;
    let columns = tx
        .prepare(
            "SELECT name FROM pragma_table_info('history_' || ?1, 'main') WHERE \"notnull\"
             OR name IN (SELECT name FROM pragma_table_info(?1, 'history'))",
        )?
        .query_map(params![table], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .join(", ");
    let inserted = tx.execute(
        &format!(
            "INSERT OR IGNORE INTO main.history_{table} ({columns}) SELECT {columns} FROM history.{table}"
        ),
        [],
    )?;
    Ok(Imported { read, inserted })
}
