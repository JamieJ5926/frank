//! The durable session archive: every transcript entry and every model call, kept in one sqlite
//! file (`<agent_dir>/data/sessions.sqlite` unless `sessionSearch.archivePath` names another).
//!
//! Unlike the disposable search index in `session_search`, the archive never deletes a row. A
//! session file the user removes keeps its messages here. `archive` walks every configured source
//! root (Frank's own, named `frank`, and the `sessionSearch.roots` entries) and writes each file's
//! new entries, keeping one checkpoint per file, so a rerun with nothing new writes nothing. A
//! checkpoint records the roles it was archived with, so a pass that keeps more roles re-reads the
//! files it changed in full. Each row carries the name of the source it came from. `search` reads only this database.
//!
//! The same file also holds the markdown documents and the TSV rows `sessionSearch.docRoots` names (`doc`
//! and `doc_table_row`, each with an FTS5 index), the program tables `metrics::program` imports (`unit`, `verdict`, `build`,
//! `landing`), the gate's steps (`gate_step`, from `gate-steps.tsv`), the machine's capacity
//! samples (`capacity_sample`, from `capacity.tsv`) and the gate's `landings.tsv` (`landing_log`).
//! `run` is the one pass the command and the daemon's interval both make; a source that cannot be read is a warning and never stops the
//! messages from being archived.
//!
//! The `usage_events` table keeps the column shape of old Frank's `usage_events` (`frank_chat/src/
//! cpamp.rs:448`) and is filled from the metrics `call` table. The FTS5 external-content table and
//! its insert trigger follow the donor's history store
//! (`packages/coding-agent/src/session/history-storage.ts`).

use std::borrow::Borrow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use chrono::DateTime;
use frank_types::{
    AssistantContent, AssistantMessage, Call, LaneState, Message, Outcome, ToolCall, Usage, UserContent, UserMessageContent,
};
pub use rusqlite::Connection; use rusqlite::types::ValueRef;
use rusqlite::{OpenFlags, OptionalExtension, Transaction, TransactionBehavior, named_params, params, params_from_iter};
use sha2::{Digest, Sha256};

use frank_fs::path_utils::{expand_path, resolve_under};

use crate::child_ledger::{ChildEntry, read};
use crate::index::{self, Store};
use crate::metrics::program as program_import;
use crate::metrics::rollup;
use crate::path_alias;
use crate::paths::{RunEnv, sessions_root};
use crate::private_store;
use crate::session_search::{iso_millis, modified_ms, rows};
use frank_session::session::SessionManager;
use frank_session::session::entries::{SessionEntry, SessionHeader};
use frank_session::session::store::{is_foreign_preamble, parse_entry_line};
use frank_session::session::store_caps::{COMPRESSED_SUFFIX, plain_path, read_transcript, read_transcript_prefix, resolve_transcript};
use frank_settings::decision::DecisionSettings;
use frank_settings::gate::GateSettings;
use frank_settings::judge::JudgeSettings;
use frank_settings::kb::KbSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::program::ProgramSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::sessions::SessionsSettings;
use frank_settings::task::TaskSettings;

pub mod ask_outcomes; pub mod asks; pub mod cold; pub mod cold_seal; pub mod decision_calls; pub mod history_import; pub mod job_labels; pub mod lane_facts; pub mod redact;
mod brief_lines; pub mod chat_asks; pub mod issue_lanes; pub mod progress_rows; mod relay_links; pub mod tracked_asks;
mod bakeoff; pub use bakeoff::BAKE_LABEL_PATTERN; mod checkpoint; mod listing;
mod lane_orphans; mod lane_run; mod lane_settle;
mod lane_waits; mod reach; mod yield_evidence;
use reach::reach_sets;
pub mod lanes_tsv; mod reported_head_patterns; mod review; mod verdicts; pub mod search; pub(crate) mod tool_rows; mod fts_merge; mod tool_prune;
mod appended; pub use appended::insert_appended_entry;
mod dropped; use dropped::drop_rows_not_in;
mod archive_roles; use archive_roles::default_roles;
mod doc_tables; mod doc_tags; mod lane_tags;
pub mod tag_query;
pub mod hit_move;
mod landed_ancestry; use landed_ancestry::{mark_foreign_landed_by_ancestry, mark_master_landed_by_ancestry};
mod head_identity; use head_identity::{same_commit, sha_key}; mod queue_trigger; pub use queue_trigger::{queue_ready_head, review_pass_head, verdict_pass_head};

pub(crate) use checkpoint::{Checkpoint, appended_entries, appended_entries_shared, checkpoint_position, open_transcript, position_hashes};
use checkpoint::{read_checkpoint, renamed, stem_name};
use lane_run::{LaneInput, LaneRun, backfill_lane_facts, delete_left_behind_reviews, keep_stored_identity, lane_run, rebuild_lost_rows, upsert_lane, upsert_stub, write_outcome_inputs};
pub use lane_run::LaneRepair;
use review::{backfill_lane_reports, backfill_ready_shas, backfill_review_runs, store_run_windows, write_granted_ids}; use verdicts::backfill_lane_verdicts; pub use verdicts::{ingest_lane_report, ingest_verdict_lane};
pub use review::{HeadReviewBlocker, HeadReviewOutcome, HeadReviewUnresolved, ReviewIngestOutcome, full_sha, full_sha_in, head_has_review_row, head_review_blocker, head_review_blocker_donor, head_review_blocker_fallback, head_review_outcome, head_sha_of, ingest_review_lane, ingest_review_run, ingest_review_run_deadline, reported_head};
pub use asks::{record_entry, record_one, repeat_siblings}; pub use lane_settle::{SettledMark, mark_lane_settled, mark_lanes_settled};
pub use review::{review_head, transcript_head, transcript_report};
pub use search::{Hit, recall, recall_block, search, search_docs_under};
use tool_rows::{answers_unseen_call, backfill_root_tool_rows, insert_tool_rows, mark_tool_indexed, stored_lane, tool_call_rows, transcripts_without_tool_rows, write_tool_rows};

/// The most of a file the session header is read from. A header that does not end within it is not
/// found, so the file is skipped with a warning.
const HEADER_BYTES: u64 = 64 * 1024;

/// The revision of the roles and lane a row is written under. Revision 1 gives a Custom message its
/// own role, `custom:<customType>`, and writes each lane message row's `lane` and `seat`. A file
/// checkpointed under an older revision holds its custom messages as `user` and its lane rows with
/// no lane, so `open()` makes it read again. Revision 2 adds the lane wait columns that `lane_waits` fills.
/// Revision 3 gives a lane transcript that has no `lane` header the lane whose record names it, so its
/// messages are no longer root messages; the full re-read it forces also writes `lane_runs.ask` on a
/// row archived before that column existed. Revision 4 labels each row's turn source in provenance
/// (typed/mail/background-task/background-job/advisor/unknown, #520), so an unchanged file re-reads.
/// Revision 5 labels a user row of a child file `injected` instead of `typed`, since the parent
/// wrote it; a file checkpointed under revision 4 is read in full so those rows are relabelled.
const ROLE_REVISION: i64 = 5;
/// The `archived_file.tool_indexed` value saying every row of the file got the header's owner since the
/// lane step last wrote tool rows. Under 1 (what older builds write) or 0 that is not known.
const OWNERS_RECONCILED: i64 = 2;

/// The source name of Frank's own session root.
pub const FRANK_SOURCE: &str = "frank";

const DDL: &str = r"
CREATE TABLE IF NOT EXISTS usage_events (
  id INTEGER PRIMARY KEY, timestamp_ms INTEGER, provider TEXT, model TEXT, auth_label_snapshot TEXT,
  account_snapshot TEXT, failed INTEGER, fail_status_code INTEGER, outcome TEXT, fail_class TEXT,
  rate_limit TEXT, input_tokens INTEGER,
  output_tokens INTEGER, reasoning_tokens INTEGER, cached_tokens INTEGER,
  cache_write_tokens INTEGER, cache_write_1h_tokens INTEGER, cost_nano INTEGER, cost_source TEXT,
  latency_ms INTEGER,
  ttft_ms INTEGER, reasoning_effort TEXT, service_tier TEXT, requested_model TEXT,
  resolved_model TEXT, total_tokens INTEGER, session_id TEXT NOT NULL, entry_id TEXT NOT NULL,
  UNIQUE (session_id, entry_id));
CREATE TABLE IF NOT EXISTS session_messages (
  id INTEGER PRIMARY KEY, workspace TEXT NOT NULL, session_file TEXT NOT NULL, seq INTEGER NOT NULL,
  timestamp_ms INTEGER NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL, model TEXT,
  source TEXT NOT NULL DEFAULT 'frank', entry_id TEXT NOT NULL, lane TEXT, seat TEXT, tool TEXT,
  command TEXT, decision_label TEXT, UNIQUE (session_file, entry_id));
-- The newest-first walk of `frank sessions search` (SEARCH in session_archive/search.rs) reads this index and stops at its LIMIT.
CREATE INDEX IF NOT EXISTS session_messages_timestamp ON session_messages(timestamp_ms);
CREATE INDEX IF NOT EXISTS session_messages_user_seq ON session_messages(session_file, seq) WHERE role = 'user';
CREATE INDEX IF NOT EXISTS session_messages_session_seq ON session_messages(session_file, seq);
CREATE TABLE IF NOT EXISTS tool_row_floor (id INTEGER PRIMARY KEY CHECK (id = 1), cutoff_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS fts_merge_state (id INTEGER PRIMARY KEY CHECK (id = 1), last_merge_ms INTEGER NOT NULL, merging INTEGER NOT NULL);
-- The hash of the master repo's refs that the unknown lane rows were last checked against (`cache_git_outcomes`).
CREATE TABLE IF NOT EXISTS outcome_refs (id INTEGER PRIMARY KEY CHECK (id = 1), fingerprint TEXT NOT NULL);
-- The one-time repair of model labels to count only turn calls (`job_labels::repair_models_from_metrics`).
CREATE TABLE IF NOT EXISTS label_model_backfill (id INTEGER PRIMARY KEY CHECK (id = 1), done_ms INTEGER NOT NULL);
-- The one-time restart of the older-run labels so a `.md` playbook gets its kind (`job_labels::label_changed_jobs`).
CREATE TABLE IF NOT EXISTS label_kind_backfill (id INTEGER PRIMARY KEY CHECK (id = 1), done_ms INTEGER NOT NULL);
-- The one-time restart of the older-run labels for their project, reviews and price (`job_labels::folder_project`).
CREATE TABLE IF NOT EXISTS label_source_backfill (id INTEGER PRIMARY KEY CHECK (id = 1), done_ms INTEGER NOT NULL);
-- The one-time restart of the older-run labels for their review head, which a 7 to 39 character head kept (`job_labels::HEAD_BACKFILL_DONE`).
CREATE TABLE IF NOT EXISTS label_head_backfill (id INTEGER PRIMARY KEY CHECK (id = 1), done_ms INTEGER NOT NULL);
-- The one-time rewind of the backlog cursor, so the jobs a lead's child started are labelled (`job_labels::BACKLOG_BACKFILL_DONE`).
CREATE TABLE IF NOT EXISTS label_backlog_backfill (id INTEGER PRIMARY KEY CHECK (id = 1), done_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS user_asks (id integer primary key, kind text, text text, mentions integer, first_nz text, last_nz text, raw_ids text, msg_ids text, status text default 'open', outcome text, outcome_reason text, outcome_reply text, outcome_ms integer);
CREATE VIRTUAL TABLE IF NOT EXISTS session_messages_fts USING fts5(
  text, content='session_messages', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS session_messages_ai AFTER INSERT ON session_messages BEGIN
  INSERT INTO session_messages_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS session_messages_au AFTER UPDATE OF text ON session_messages BEGIN
  INSERT INTO session_messages_fts(session_messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
  INSERT INTO session_messages_fts(rowid, text) VALUES (new.id, new.text);
END;
CREATE TRIGGER IF NOT EXISTS session_messages_ad AFTER DELETE ON session_messages BEGIN
  INSERT INTO session_messages_fts(session_messages_fts, rowid, text) VALUES ('delete', old.id, old.text);
END;
CREATE TABLE IF NOT EXISTS archived_file (
  path TEXT PRIMARY KEY, workspace TEXT NOT NULL, session_id TEXT NOT NULL, name TEXT NOT NULL,
  mtime_ms INTEGER NOT NULL, size INTEGER NOT NULL, seq INTEGER NOT NULL,
  archived_at_ms INTEGER NOT NULL, source TEXT NOT NULL DEFAULT 'frank');
-- A .jsonl with no session header, by its mtime and size, so an unchanged one is not read again.
CREATE TABLE IF NOT EXISTS headerless_file (path TEXT PRIMARY KEY, mtime_ms INTEGER NOT NULL, size INTEGER NOT NULL);
-- The header line of a candidate, by its mtime and size, so an unchanged one that is never checkpointed (a
-- deduplicated copy) is not read again.
CREATE TABLE IF NOT EXISTS candidate_header (
  path TEXT PRIMARY KEY, mtime_ms INTEGER NOT NULL, size INTEGER NOT NULL, line TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS doc (
  id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, source TEXT NOT NULL, title TEXT NOT NULL,
  mtime_ms INTEGER NOT NULL, size INTEGER NOT NULL, text TEXT NOT NULL,
  archived_at_ms INTEGER NOT NULL);
CREATE VIRTUAL TABLE IF NOT EXISTS doc_fts USING fts5(
  title, text, content='doc', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS doc_ai AFTER INSERT ON doc BEGIN
  INSERT INTO doc_fts(rowid, title, text) VALUES (new.id, new.title, new.text);
END;
CREATE TRIGGER IF NOT EXISTS doc_au AFTER UPDATE ON doc BEGIN
  INSERT INTO doc_fts(doc_fts, rowid, title, text) VALUES ('delete', old.id, old.title, old.text);
  INSERT INTO doc_fts(rowid, title, text) VALUES (new.id, new.title, new.text);
END;
CREATE TABLE IF NOT EXISTS landing_log (
  ts TEXT NOT NULL, unit TEXT NOT NULL, sha TEXT NOT NULL, duration TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (ts, unit, sha));
-- Exact input heads named by the batch receipt's review cell. The lane list is not head evidence.
CREATE TABLE IF NOT EXISTS landing_batch_head (
  ready_sha TEXT NOT NULL, ts TEXT NOT NULL, unit TEXT NOT NULL, sha TEXT NOT NULL,
  PRIMARY KEY (ready_sha, ts, unit, sha));
 CREATE TABLE IF NOT EXISTS tag (
   owner_table TEXT NOT NULL,
   owner_id INTEGER NOT NULL,
   tag TEXT NOT NULL,
   why TEXT,
   PRIMARY KEY (owner_table, owner_id, tag));
-- The documents whose tags are derived from their stored text, and the rules they were derived under
-- (session_archive/doc_tags.rs). A write of a document's text drops its row, so its tags are derived again.
CREATE TABLE IF NOT EXISTS doc_tagged (doc_id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
CREATE TRIGGER IF NOT EXISTS doc_tagged_au AFTER UPDATE OF text ON doc BEGIN
  DELETE FROM doc_tagged WHERE doc_id = old.id;
END;
CREATE TABLE IF NOT EXISTS lane_runs (
  lane TEXT PRIMARY KEY, session_id TEXT NOT NULL, transcript TEXT NOT NULL,
  source TEXT NOT NULL DEFAULT 'frank', workspace TEXT NOT NULL,
  label TEXT, parent TEXT, depth INTEGER, seat TEXT,
  playbook TEXT, unit TEXT, branch TEXT, model TEXT,
  model_calls INTEGER NOT NULL DEFAULT 0, models TEXT, thinking TEXT,
  planner_children INTEGER NOT NULL DEFAULT 0, reviewer_children INTEGER NOT NULL DEFAULT 0,
  other_children INTEGER NOT NULL DEFAULT 0, child_states TEXT,
  tool_calls INTEGER NOT NULL DEFAULT 0, tool_time_ms INTEGER NOT NULL DEFAULT 0, tool_time TEXT,
  model_time_ms INTEGER NOT NULL DEFAULT 0, wall_ms INTEGER,
  input_tokens INTEGER NOT NULL DEFAULT 0, output_tokens INTEGER NOT NULL DEFAULT 0,
  cached_tokens INTEGER NOT NULL DEFAULT 0, total_tokens INTEGER NOT NULL DEFAULT 0,
  cost_nano INTEGER NOT NULL DEFAULT 0, rule_violations TEXT,
  state TEXT, error TEXT, ready_sha TEXT, ready_at_ms INTEGER,
  landed INTEGER NOT NULL DEFAULT 0, landed_sha TEXT, landed_at_ms INTEGER,
  updated_at_ms INTEGER NOT NULL, issue INTEGER, started_ms INTEGER, queued_at_ms INTEGER, cost_source TEXT, profile TEXT,
  build_sha TEXT, seat_text_sha TEXT, head TEXT, seat_write INTEGER NOT NULL DEFAULT 0,
  report_routine INTEGER NOT NULL DEFAULT 0, report TEXT, pr_url TEXT, delivered_by TEXT, pushed_to TEXT,
  outcome_basis TEXT, outcome TEXT, accepted_yield TEXT,
  child_wait_s INTEGER, slot_wait_s INTEGER, load_wait_s INTEGER, gate_s INTEGER, idle_s INTEGER,
  job_wait_s INTEGER, failure_class TEXT, failure_cause TEXT);
CREATE TABLE IF NOT EXISTS lane_prs (
  lane TEXT NOT NULL, repo TEXT NOT NULL, pr_number INTEGER NOT NULL, url TEXT NOT NULL,
  PRIMARY KEY (lane, url));
-- The verdict inputs each lane's `verdict` row was last computed from (see `verdicts::verdict_stamp`).
CREATE TABLE IF NOT EXISTS verdict_checkpoint (
  lane TEXT PRIMARY KEY, stamp TEXT NOT NULL);
-- The run of a lane that shares its transcript with a revive (`review::store_run_windows`).
CREATE TABLE IF NOT EXISTS lane_run_windows (
  lane TEXT PRIMARY KEY, start_s INTEGER, end_s INTEGER);
CREATE TABLE IF NOT EXISTS review_briefs (
  sha256 TEXT PRIMARY KEY, text TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS review_runs (
  id INTEGER PRIMARY KEY, run_key TEXT NOT NULL UNIQUE, source TEXT NOT NULL, lane TEXT, label TEXT,
  parent_unit TEXT, repo_range TEXT, brief_sha256 TEXT, role_sha256 TEXT, seat TEXT, model TEXT,
  models TEXT, thinking TEXT, model_calls INTEGER, tool_calls INTEGER, total_tokens INTEGER,
  cost_nano INTEGER, minutes REAL, state TEXT, started_ms INTEGER, verdict_line TEXT,
  overall_correctness TEXT, findings_count INTEGER NOT NULL DEFAULT 0, transcript_size INTEGER);
CREATE INDEX IF NOT EXISTS review_runs_unit ON review_runs (parent_unit);
CREATE TABLE IF NOT EXISTS review_findings (
  id INTEGER PRIMARY KEY, run_id INTEGER NOT NULL REFERENCES review_runs(id), ordinal INTEGER NOT NULL,
  file_path TEXT, line_start INTEGER, line_end INTEGER, priority TEXT, confidence REAL,
  title TEXT NOT NULL DEFAULT '', body TEXT NOT NULL DEFAULT '',
  label TEXT NOT NULL DEFAULT 'unlabelled' CHECK (label IN ('accepted','rejected','unlabelled')),
  labelled_by TEXT, labelled_at_ms INTEGER, UNIQUE (run_id, ordinal));
";

const LANE_RESULTS_DDL: &str = include_str!("session_archive/lane_results.sql");

/// The program tables. `unit`, `verdict`, `build` and `landing` are diffed by primary key from the
/// orchestration store on every pass: only new or changed rows are written, and rows absent from the
/// source are deleted; `build` also takes the columns `open` adds. `gate_step` and `capacity_sample`
/// only grow, one row per step and per sample.
const PROGRAM_DDL: &str = r#"
-- The program tables hold the orchestration store's own record, imported beside the call data:
-- what each unit is, how it was judged, what its build cost and which landing carries it.
CREATE TABLE IF NOT EXISTS unit (
  id TEXT NOT NULL PRIMARY KEY, stack TEXT NOT NULL DEFAULT '', state TEXT NOT NULL DEFAULT '',
  sha TEXT, pr TEXT, branch TEXT
);
CREATE TABLE IF NOT EXISTS verdict (
  unit TEXT NOT NULL, sha TEXT NOT NULL, ts TEXT NOT NULL DEFAULT '',
  pass INTEGER, reason TEXT NOT NULL DEFAULT '', verifier TEXT,
  PRIMARY KEY (unit, sha, ts)
);
CREATE INDEX IF NOT EXISTS verdict_unit ON verdict (unit);
-- Superseded PASS verdicts replaced by an affirmative FAIL, keeping the PASS at its original timestamp.
CREATE TABLE IF NOT EXISTS verifier_verdict_history (
  unit TEXT NOT NULL, sha TEXT NOT NULL, ts TEXT NOT NULL DEFAULT '',
  pass INTEGER, reason TEXT NOT NULL DEFAULT '', verifier TEXT, lane TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS verifier_verdict_history_key ON verifier_verdict_history
  (unit, sha, ts, COALESCE(pass, -1), COALESCE(verifier, ''), COALESCE(lane, ''));
CREATE INDEX IF NOT EXISTS verifier_verdict_history_unit ON verifier_verdict_history (unit, ts);
CREATE TABLE IF NOT EXISTS build (
  unit TEXT NOT NULL, profile TEXT NOT NULL, ts TEXT NOT NULL,
  seconds REAL, bytes INTEGER,
  PRIMARY KEY (unit, profile, ts)
);
CREATE TABLE IF NOT EXISTS landing (
  tag TEXT NOT NULL PRIMARY KEY, sha TEXT NOT NULL, ts TEXT, units TEXT NOT NULL DEFAULT ''
);
-- One row per step of a gate run, from `gate-steps.tsv`.
CREATE TABLE IF NOT EXISTS gate_step (
  run TEXT NOT NULL, branch TEXT NOT NULL, sha TEXT NOT NULL, step TEXT NOT NULL,
  seconds REAL, result TEXT NOT NULL, ts TEXT NOT NULL, lane TEXT, unit TEXT,
  PRIMARY KEY (run, branch, sha, step, ts)
);
-- One row per sample of `capacity.tsv`: `row_json` holds every named column of the sample.
CREATE TABLE IF NOT EXISTS capacity_sample (
  ts TEXT NOT NULL PRIMARY KEY, build TEXT, row_json TEXT NOT NULL
);
-- Where the TSV mirror imports (`landing_log`, `gate_step`, `capacity_sample`) stopped in each file:
-- `parsed_bytes` through the last complete line, verified by the head/tail hashes over the bytes
-- around it before a pass trusts it, and by `header_hash` for `capacity.tsv`'s header line.
CREATE TABLE IF NOT EXISTS tsv_checkpoint (
  path TEXT PRIMARY KEY, parsed_bytes INTEGER NOT NULL,
  head_hash TEXT NOT NULL DEFAULT '', tail_hash TEXT NOT NULL DEFAULT '',
  header_hash TEXT NOT NULL DEFAULT ''
);
"#;

/// Each `USAGE_*` pair is a stage and an apply, run by `staged_write` with the metrics database attached.
/// The stage reads millions of rows into a temp table and takes no write lock on the archive; the apply
/// writes only the staged rows, so the lock is held briefly and other writers do not time out on it.
///
/// This pair drops the copies whose origin row now exists, in the archive or in the metrics `call`
/// table, so a copied call is counted once, from its origin. Runs before `USAGE_INSERT`.
/// A copy has its own entry id and timestamp, so it is matched by the call's identity: provider,
/// requested model, attempt, request start and end. A row with a NULL in any of them matches nothing.
/// A relayed call's own row is also dropped once the metrics merge has removed it and its journal twin
/// stays in metrics, because the twin keeps the call counted once.
const USAGE_COPY_DROP: (&str, &str) = (
    "
CREATE TEMP TABLE usage_stage AS SELECT u.id FROM usage_events u WHERE (u.copied = 1 AND (
  EXISTS (SELECT 1 FROM metrics.call c WHERE c.request_start_ms = u.request_start_ms AND c.done_ms = u.done_ms
    AND c.provider = u.provider AND c.model_requested = u.requested_model AND c.attempt = u.attempt AND c.copied = 0)
  OR (u.provider, u.requested_model, u.attempt, u.request_start_ms, u.done_ms) IN (
    SELECT provider, requested_model, attempt, request_start_ms, done_ms FROM usage_events WHERE copied = 0)))
  OR (u.copied = 0 AND u.entry_id GLOB 'relay-*' AND NOT EXISTS (SELECT 1 FROM metrics.call m WHERE m.session_id = u.session_id AND m.entry_id = u.entry_id)
    AND EXISTS (SELECT 1 FROM metrics.call j WHERE j.request_start_ms = u.request_start_ms AND j.done_ms = u.done_ms
      AND j.provider = u.provider AND j.model_requested = u.requested_model AND j.attempt = u.attempt AND j.copied = 0
      AND j.entry_id NOT GLOB 'relay-*' AND j.input_tokens IS u.input_tokens AND j.output_tokens IS u.output_tokens
      AND j.cache_read_tokens IS u.cached_tokens AND j.cache_write_tokens IS u.cache_write_tokens))",
    "DELETE FROM usage_events WHERE id IN (SELECT id FROM temp.usage_stage)",
);

/// Copies one row per model call from the metrics `call` table. Only calls whose `(session_id, entry_id)`
/// key the archive does not hold are staged, so a rerun adds only the calls it has not seen. `failed` is 1
/// only for a provider failure; an aborted call is named by `outcome`, not counted as failed.
const USAGE_INSERT: (&str, &str) = (
    "
CREATE TEMP TABLE usage_stage AS SELECT ts_ms, provider, COALESCE(model_served, model_requested), account, account,
  CASE WHEN outcome = 'error' AND (http_status IS NOT NULL OR error_class IN ('transport', 'provider')) THEN 1 ELSE 0 END,
  http_status, outcome, error_class, rate_limit, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens,
  cache_write_tokens, cache_write_1h_tokens, cost_nano, cost_source,
  CASE WHEN done_ms IS NULL OR request_start_ms IS NULL THEN NULL
    ELSE done_ms - request_start_ms END,
  CASE WHEN first_token_ms IS NULL OR request_start_ms IS NULL THEN NULL
    ELSE first_token_ms - request_start_ms END,
  NULL, NULL, model_requested, model_served, total_tokens, session_id, entry_id, copied, turn_id,
  attempt, request_start_ms, done_ms
FROM metrics.call c WHERE NOT EXISTS (
  SELECT 1 FROM usage_events u WHERE u.session_id = c.session_id AND u.entry_id = c.entry_id)",
    "
INSERT OR IGNORE INTO usage_events (timestamp_ms, provider, model, auth_label_snapshot,
  account_snapshot, failed, fail_status_code, outcome, fail_class, rate_limit, input_tokens, output_tokens,
  reasoning_tokens, cached_tokens, cache_write_tokens, cache_write_1h_tokens, cost_nano, cost_source,
  latency_ms, ttft_ms, reasoning_effort, service_tier, requested_model,
  resolved_model, total_tokens, session_id, entry_id, copied, turn_id, attempt, request_start_ms, done_ms)
SELECT * FROM temp.usage_stage",
);

/// Fills the cache-write and cost columns of rows the older schema wrote without them. Runs on
/// every pass, but stages only rows where the `call` row differs in one of the columns, so a rerun
/// writes nothing. A row whose `call` row the index no longer holds has no source for the columns and
/// stays NULL on every pass.
const USAGE_BACKFILL: (&str, &str) = (
    "
CREATE TEMP TABLE usage_stage AS SELECT u.id, m.cache_write_tokens, m.cache_write_1h_tokens,
  m.cost_nano, m.cost_source
FROM usage_events u JOIN metrics.call m ON m.session_id = u.session_id AND m.entry_id = u.entry_id
WHERE u.cache_write_tokens IS NULL AND (m.cache_write_tokens IS NOT u.cache_write_tokens
  OR m.cache_write_1h_tokens IS NOT u.cache_write_1h_tokens
  OR m.cost_nano IS NOT u.cost_nano OR m.cost_source IS NOT u.cost_source)",
    "
UPDATE usage_events
SET cache_write_tokens = t.cache_write_tokens,
  cache_write_1h_tokens = t.cache_write_1h_tokens,
  cost_nano = t.cost_nano,
  cost_source = t.cost_source
FROM temp.usage_stage t
WHERE usage_events.id = t.id",
);

/// Fills `turn_id` of rows the older schema wrote without it. `USAGE_INSERT` skips a row the archive
/// already holds, so it keeps NULL until this runs. A row whose `call` row has no turn stays NULL.
const USAGE_TURN_BACKFILL: (&str, &str) = (
    "
CREATE TEMP TABLE usage_stage AS SELECT u.id, m.turn_id
FROM usage_events u JOIN metrics.call m ON m.session_id = u.session_id AND m.entry_id = u.entry_id
WHERE u.turn_id IS NULL AND m.turn_id IS NOT NULL",
    "
UPDATE usage_events SET turn_id = t.turn_id FROM temp.usage_stage t WHERE usage_events.id = t.id",
);

/// One root the archive walks. Every row read from it carries `name` as its `source`.
#[derive(Debug, Clone)]
pub struct SourceRoot {
    pub name: String,
    pub root: PathBuf,
}

/// What the caller knows about a lane, beside its transcript: its id, label, parent, depth, seat and
/// branch, how it ended, its report and the transcript's path. `archive` matches a transcript to a
/// record by path and takes the record's facts over the transcript's own.
#[derive(Debug, Clone)]
pub struct LaneRecord {
    pub id: String,
    pub label: Option<String>,
    pub parent: Option<String>,
    pub depth: Option<u16>,
    pub seat: Option<String>,
    pub branch: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub report: Option<String>,
    pub transcript: Option<String>,
    /// The lane's settled head sha, the `head` column of its `lanes.tsv` row. Absent on an older row.
    pub head: Option<String>,
    /// The profile the lane was spawned under, from the daemon's `lanes.tsv` row. Absent on an older row.
    pub profile: Option<String>,
    /// Whether the lane held a write grant, the `write` column of its row. Absent on an older row,
    /// which reads as read-only: a `READY <sha>` is a landing claim only from a lane that may commit.
    pub write: bool,
    /// The lane this one revived, so it shares that lane's transcript.
    pub revived_from: Option<String>,
    /// Unix seconds the lane was admitted and settled: its own run within a shared transcript.
    pub started_at: Option<u64>,
    pub settled_at: Option<u64>,
}

/// One skip class: the files it counted and the first one, which the printed line names.
#[derive(Debug, Default)]
pub struct Class {
    pub count: usize,
    pub first: Option<String>,
}

impl Class {
    fn note(&mut self, path: &Path) {
        self.count += 1;
        if self.first.is_none() {
            self.first = Some(path.display().to_string());
        }
    }
}

/// Why a `.jsonl` the walk reached did not add its messages. Each class is printed on every run, even at zero.
#[derive(Debug, Default)]
pub struct Skips {
    pub symlink: Class,
    pub unreadable_dir: Class,
    pub unreadable: Class,
    pub no_header: Class,
    pub rejected: Class,
    pub deduplicated: Class,
    pub changed_while_read: Class,
    pub no_archivable_role: Class,
}

impl Skips {
    /// Key (as printed), description, and count for each class, in print order. `unreadable_dir` is a directory, not a file, so it is not part of `files_seen`.
    pub fn classes(&self) -> [(&'static str, &'static str, &Class); 8] {
        [
            ("symlink", "symbolic link, not followed", &self.symlink),
            (
                "unreadable_dir",
                "directory not read (unreadable, or a symbolic link not followed); its files are not counted",
                &self.unreadable_dir,
            ),
            (
                "unreadable",
                "file could not be stat'd, opened or read, or vanished before it was read",
                &self.unreadable,
            ),
            (
                "no_header",
                "no session header: the first line that is not blank or foreign preamble is not one",
                &self.no_header,
            ),
            (
                "rejected",
                "the session reader rejects the file",
                &self.rejected,
            ),
            (
                "deduplicated",
                "another copy of the same session id is archived newer, or ranks higher this run",
                &self.deduplicated,
            ),
            (
                "changed_while_read",
                "changed while it was read; the next pass reads it again",
                &self.changed_while_read,
            ),
            (
                "no_archivable_role",
                "no entry has a role in sessionSearch.archiveRoles; checkpointed with no rows",
                &self.no_archivable_role,
            ),
        ]
    }
}

/// What one `archive` run did. The counts are what this run added, not the totals.
#[derive(Debug, Default)]
pub struct Report {
    /// Every `.jsonl` the walk reached (regular file or symlink).
    pub files_seen: usize,
    /// Files whose checkpoint was written or extended this run.
    pub files_updated: usize,
    /// Files whose checkpoint was unchanged, so they were not read again.
    pub files_current: usize,
    /// Every `.jsonl` that did not add messages, by the reason it did not.
    pub skipped: Skips,
    pub messages_added: usize,
    pub usage_added: usize,
    pub docs_seen: usize,
    pub docs_updated: usize,
    /// What the program import wrote, or `None` when `program.store` is unset.
    pub program: Option<program_import::ImportReport>,
    /// Build rows this run wrote, new or rewritten.
    pub builds_added: usize,
    /// Gate steps this run added; a step the archive already held does not count.
    pub gate_steps_added: usize,
    /// Capacity samples this run wrote, new or rewritten.
    pub capacity_samples_added: usize,
    pub landing_log_added: usize,
    /// Bake-off rows this run wrote: new rows and rows whose payload changed. An unchanged row does not count.
    pub bakeoff_results_added: usize,
    /// Bake-off rows this run removed: rows past the last data line of a file that shrank, with their tag rows.
    pub bakeoff_results_removed: usize,
    /// Lane transcripts found this run and written, changed ones only: a transcript the walk
    /// skipped at its checkpoint keeps the row an earlier run wrote.
    pub lanes_seen: usize,
    /// Lane rows upserted this run, rewrites of a row the pass already held included.
    pub lanes_written: usize,
    /// Lane rows the pass added; a rewrite of an existing row does not count.
    pub lanes_added: usize,
    /// The lane rows lost to a `session:` row on a compressed transcript: how many came back, wait or stay.
    pub lane_repair: LaneRepair,
    /// Lane rows whose `issue` `backfill_lane_facts` set this run, and whose issue is known.
    pub issues_numbered: usize,
    /// Reviewer runs `backfill_review_runs` wrote this run, new or changed.
    pub review_runs_ingested: usize,
    /// Whole-file session parses this pass made, and the bytes they read.
    pub parsed: crate::index::ParseCount,
    /// One row per write the pass could not make, with the cause; the command exits 1 when it is
    /// not empty.
    pub lost: Vec<LostRow>,
    pub warnings: Vec<String>,
    pub phases: PhaseTimings,
}

/// Why the pass could not write a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LostCause {
    /// Another process holds the archive's write lock and the wait ran out.
    DatabaseLock,
    /// The write broke a constraint on the row.
    Constraint,
}

impl LostCause {
    /// The cause a failed write carries, or `None` when it failed for a reason that is not a lost
    /// row (a broken schema, a bug): those stay warnings, not dropped rows. SQLite's own error code
    /// decides, so a path or a file name inside a message is never read as a database failure.
    pub fn of_error(error: &anyhow::Error) -> Option<Self> {
        let sqlite = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<rusqlite::Error>())?;
        Self::of_sqlite(sqlite)
    }

    /// The cause one SQLite error carries, by the error's own code.
    pub fn of_sqlite(error: &rusqlite::Error) -> Option<Self> {
        match error {
            rusqlite::Error::SqliteFailure(failure, _) => match failure.code {
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => {
                    Some(Self::DatabaseLock)
                }
                rusqlite::ErrorCode::ConstraintViolation => Some(Self::Constraint),
                _ => None,
            },
            _ => None,
        }
    }

    /// The cause a warning names, or `None`. Only a lock is read from text, and only when the
    /// message carries SQLite's own rendering of it (`database is locked: Error code`): a path or a
    /// file name is never a database failure. A constraint is never read from text.
    pub fn of_text(text: &str) -> Option<Self> {
        if text.contains(LOCK_TEXT) {
            Some(Self::DatabaseLock)
        } else {
            None
        }
    }

    /// The cause as the command's message names it.
    pub fn label(self) -> &'static str {
        match self {
            Self::DatabaseLock => "a database lock",
            Self::Constraint => "a constraint",
        }
    }
}

/// One write the pass could not make: what the write was, and what stopped it.
#[derive(Debug, Clone)]
pub struct LostRow {
    /// The write the row was lost to, by table and operation, e.g. `review_runs upsert (lane <id>)`.
    pub write: String,
    pub cause: LostCause,
}

/// Records one lost write, once: a step that reports the same write both as an error and as a
/// warning names it twice, and one lost row is still one row.
fn push_lost(lost: &mut Vec<LostRow>, write: String, cause: LostCause) {
    if !lost
        .iter()
        .any(|row| row.write == write && row.cause == cause)
    {
        lost.push(LostRow { write, cause });
    }
}

/// Counts a failed whole step as a lost row when a lock or a constraint stopped it, and always
/// records it as a warning naming the step.
fn lose_or_warn(report: &mut Report, write: &str, error: &anyhow::Error) {
    if let Some(cause) = LostCause::of_error(error) {
        push_lost(&mut report.lost, write.to_string(), cause);
    }
    report.warnings.push(format!("{write}: {error:#}"));
}

/// The write a pass warning names when it says the database was locked, or `None`. A step of the
/// ingest that cannot write reports it as text rather than an error, so this is the only cause read
/// from a message; the message must carry SQLite's own rendering, so a path or a file name in it
/// cannot pass for a database failure.
fn locked_write(warning: &str) -> Option<String> {
    LostCause::of_text(warning)?;
    let write = warning.split("database is locked").next()?;
    Some(
        write
            .trim_start_matches("skipping ")
            .trim_end_matches([':', ' '])
            .to_string(),
    )
}

/// SQLite's rendering of a busy wait that ran out, as it appears in a rendered message.
const LOCK_TEXT: &str = "database is locked: Error code";
/// The pause between two tries at a lock SQLite or a lock file refused at once.
const LOCK_POLL: Duration = Duration::from_millis(100);

/// Every row the archive holds, read back after a run.
#[derive(Debug, Default)]
pub struct Totals {
    pub files: i64,
    pub messages: i64,
    pub usage_events: i64,
    pub docs: i64,
    pub landing_log: i64,
    pub lane_runs: usize,
    pub review_runs: usize,
}

/// `configured` is the `sessionSearch.archivePath` value; unset means `data/sessions.sqlite`.
pub fn archive_path(agent_dir: &Path, configured: Option<&str>) -> anyhow::Result<PathBuf> {
    resolve_under(
        agent_dir,
        configured.unwrap_or_default(),
        "data/sessions.sqlite",
        "sessionSearch.archivePath",
    )
}

/// Opens the archive for reading only: the database's content and schema are never touched (no
/// directory is created, no DDL runs, `query_only` refuses writes). SQLite may create `-wal`/`-shm`
/// sidecars beside a WAL archive, so the directory must be writable.
pub fn open_read_only(
    agent_dir: &Path,
    configured: Option<&str>,
    busy_timeout_ms: u32,
) -> rusqlite::Result<Connection> {
    let path = archive_path(agent_dir, configured)
        .map_err(|_| rusqlite::Error::InvalidPath(PathBuf::from(configured.unwrap_or_default())))?;
    open_read_only_at(&path, busy_timeout_ms)
}

/// Opens the archive at `path` for reading only, setting busy timeout and `query_only`.
/// `busy_timeout_ms` is `sessionSearch.archiveReadBusyTimeoutMs`; rusqlite takes i32 milliseconds and
/// panics above that, so the value is clamped to `i32::MAX`.
pub fn open_read_only_at(path: &Path, busy_timeout_ms: u32) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_millis(u64::from(
        busy_timeout_ms.min(i32::MAX.unsigned_abs()),
    )))?;
    conn.execute_batch("PRAGMA query_only = ON")?;
    Ok(conn)
}

/// One archived message of a session file, as `session_rows` reads it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRow {
    pub role: String,
    pub text: String,
    pub timestamp_ms: i64,
    pub tool: Option<String>,
    pub command: Option<String>,
}

/// The messages the archive holds for the session file `session_file`, in order: what a transcript file
/// that is no longer on disk still shows. An empty vector means the archive holds none of its messages.
pub fn session_rows(conn: &Connection, session_file: &str) -> rusqlite::Result<Vec<SessionRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT role, text, timestamp_ms, tool, command FROM session_messages \
         WHERE session_file = ?1 ORDER BY seq, id",
    )?;
    let rows = stmt.query_map(params![session_file], |row| {
        Ok(SessionRow {
            role: row.get(0)?,
            text: row.get(1)?,
            timestamp_ms: row.get(2)?,
            tool: row.get(3)?,
            command: row.get(4)?,
        })
    })?;
    rows.collect()
}

/// The `(mtime_ms, size)` checkpoint for every archived file whose canonical path is inside `dir` and whose
/// last pass wrote user messages (its `roles` include `user`). A file without one is not answered from the
/// archive: an unchanged file is not re-read when `sessionSearch.archiveRoles` widens, so its rows may lack users.
pub fn checkpoints_in_dir(
    conn: &Connection,
    dir: &Path,
) -> rusqlite::Result<HashMap<String, (i64, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT path, mtime_ms, size FROM archived_file WHERE substr(path, 1, length(?1) + 1) = ?1 || '/' \
         AND (',' || roles || ',') LIKE '%,user,%'",
    )?;
    let dir_str = dir.to_string_lossy();
    let rows = stmt.query_map(params![dir_str], |row| {
        let path: String = row.get(0)?;
        let mtime_ms: i64 = row.get(1)?;
        let size: i64 = row.get(2)?;
        Ok((path, (mtime_ms, size)))
    })?;
    let mut checkpoints = HashMap::new();
    for row in rows {
        let (path, checkpoint) = row?;
        checkpoints.insert(path, checkpoint);
    }
    Ok(checkpoints)
}

/// The column names and every row of one read-only statement.
pub struct QueryOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
}

/// Runs one statement that must be read-only; a writing statement is refused before it runs.
pub fn query_readonly(conn: &Connection, sql: &str) -> rusqlite::Result<QueryOutput> {
    let mut statement = conn.prepare(sql)?;
    if !statement.readonly() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let columns: Vec<String> = statement
        .column_names()
        .iter()
        .map(|name| name.to_string())
        .collect();
    let mut cursor = statement.query([])?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.next()? {
        let mut values = Vec::with_capacity(columns.len());
        for index in 0..columns.len() {
            values.push(sql_value(row.get_ref(index)?));
        }
        rows.push(values);
    }
    Ok(QueryOutput { columns, rows })
}

fn sql_value(value: ValueRef<'_>) -> serde_json::Value {
    match value {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(number) => number.into(),
        ValueRef::Real(number) => serde_json::Number::from_f64(number)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            String::from_utf8_lossy(bytes).into_owned().into()
        }
    }
}

/// Shared writable open keeps SQLite's default `synchronous=FULL`; derived archive pass and
/// append-writer callers use `open_derived`.
/// Opens the archive at `path`, creating its directory and tables.
/// `busy_timeout_ms` is `sessionSearch.archiveBusyTimeoutMs`: how long a write waits for another process's lock.
/// rusqlite takes i32 milliseconds and panics above it, so a larger value is clamped to `i32::MAX`.
pub fn open(path: &Path, busy_timeout_ms: u64) -> anyhow::Result<Connection> {
    if let Some(parent) = path.parent() {
        private_store::private_dir(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    private_store::private_sqlite(path)?;
    let conn = Connection::open(path)
        .with_context(|| format!("cannot open session archive {}", path.display()))?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms.min(i32::MAX as u64)))?;
    // The instant this open began, for re-capping the migration wait below: one timeout applies per
    // lock wait, so a fixed one stacks across WAL setup, the schema batch and the migration.
    let busy_timeout = Duration::from_millis(busy_timeout_ms.min(i32::MAX as u64));
    let opened_at = Instant::now();
    // SQLite takes `auto_vacuum` only before the first page is written, which the WAL switch below does.
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    if pages == 0 {
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    }
    // Two connections switching a new store to WAL at once get Busy without the busy handler being
    // called, so this one statement is retried for the same wait.
    while let Err(error) = conn.pragma_update(None, "journal_mode", "WAL") {
        if error.sqlite_error_code() != Some(rusqlite::ErrorCode::DatabaseBusy)
            || opened_at.elapsed() >= busy_timeout
        {
            return Err(error.into());
        }
        std::thread::sleep(LOCK_POLL);
    }
    conn.execute_batch(&format!(
        "{DDL}{}{}{}{}{}{PROGRAM_DDL}{}{}{}{LANE_RESULTS_DDL}",
        history_import::DDL,
        bakeoff::DDL,
        doc_tables::DDL,
        lane_tags::DDL,
        lane_facts::LANE_FACTS_DDL,
        decision_calls::DECISION_CALLS_DDL,
        cold::SEGMENT_DDL,
        relay_links::RELAY_LINK_DDL
    ))?;
    bakeoff::drop_empty_comparison_result(&conn)?;
    // usage_events gains the cache-write and cost columns the metrics `call` row always had, and
    // lane_runs gains the issue and start columns; the backfills fill the existing rows on the next pass.
    let columns: Vec<(&str, &str, &str)> = [
        ("usage_events", "cache_write_tokens", "INTEGER"),
        ("usage_events", "cache_write_1h_tokens", "INTEGER"),
        ("usage_events", "cost_nano", "INTEGER"),
        ("usage_events", "cost_source", "TEXT"),
        ("usage_events", "rate_limit", "TEXT"),
        // The call's own outcome and its error class beside the failed flag; a row copied before them reads NULL.
        ("usage_events", "outcome", "TEXT"),
        ("usage_events", "fail_class", "TEXT"),
        ("usage_events", "copied", "INTEGER NOT NULL DEFAULT 0"),
        // The call's turn in its session; a row copied before it reads NULL until USAGE_TURN_BACKFILL.
        ("usage_events", "turn_id", "INTEGER"),
        // The rest of the call's identity, which USAGE_COPY_DROP matches a copy to its origin by; a row
        // copied before them reads NULL and matches nothing.
        ("usage_events", "attempt", "INTEGER"),
        ("usage_events", "request_start_ms", "INTEGER"),
        ("usage_events", "done_ms", "INTEGER"),
        // A build row gains the hold's exit status, queue wait, branch and machine from
        // `builds.tsv`.
        ("build", "branch", "TEXT"),
        ("build", "exit", "INTEGER"),
        ("build", "wait_seconds", "REAL"),
        ("build", "machine", "TEXT"),
        ("lane_runs", "issue", "INTEGER"),
        ("lane_runs", "ask", "INTEGER"),
        // 1 once `ask` was read from the lane's own transcript; 0 keeps `backfill_lane_facts` reading it.
        ("lane_runs", "ask_checked", "INTEGER NOT NULL DEFAULT 0"),
        ("lane_runs", "started_ms", "INTEGER"),
        ("lane_runs", "queued_at_ms", "INTEGER"),
        ("lane_runs", "cost_source", "TEXT"),
        ("lane_runs", "profile", "TEXT"),
        // The daemon build that started the lane and the seat text it loaded; NULL on an older row.
        ("lane_runs", "build_sha", "TEXT"),
        ("lane_runs", "seat_text_sha", "TEXT"),
        // The outcome columns (an earlier issue): the head and the seat's write grant and ROUTINE report and PR url
        // come from each pass's lane record and transcript; the git cache and the outcome are derived.
        ("lane_runs", "head", "TEXT"),
        ("lane_runs", "seat_write", "INTEGER NOT NULL DEFAULT 0"),
        ("lane_runs", "report_routine", "INTEGER NOT NULL DEFAULT 0"),
        ("lane_runs", "report_blocked", "INTEGER NOT NULL DEFAULT 0"),
        // The text `frank lane show --report` prints, bounded by `lanes.reportPageBytes`; NULL when the lane has none.
        ("lane_runs", "report", "TEXT"),
        ("lane_runs", "pr_url", "TEXT"),
        ("lane_runs", "outcome_rule", "INTEGER NOT NULL DEFAULT 0"),
        ("lane_runs", "claimed_head", "TEXT"),
        ("lane_runs", "delivered_by", "TEXT"),
        ("lane_runs", "pushed_to", "TEXT"),
        ("lane_runs", "outcome_basis", "TEXT"),
        // The hash of the basis the git cache last checked (`unknown ` first when a sha was missing).
        ("lane_runs", "outcome_check", "TEXT"),
        ("lane_runs", "outcome", "TEXT"), ("lane_runs", "accepted_yield", "TEXT"),
        // 1 after a pass has written this transcript's tool rows, including a lane that made none.
        ("lane_runs", "tool_indexed", "INTEGER NOT NULL DEFAULT 0"),
        ("lane_runs", "child_wait_s", "INTEGER"),
        ("lane_runs", "slot_wait_s", "INTEGER"),
        ("lane_runs", "load_wait_s", "INTEGER"),
        ("lane_runs", "gate_s", "INTEGER"),
        ("lane_runs", "idle_s", "INTEGER"),
        ("lane_runs", "job_wait_s", "INTEGER"),
        ("lane_runs", "failure_class", "TEXT"),
        ("lane_runs", "failure_cause", "TEXT"),
        // The lane and unit a gate step ran for (columns 11 and 12 of `gate-steps.tsv`); NULL on an older row.
        ("gate_step", "lane", "TEXT"),
        ("gate_step", "unit", "TEXT"),
        // An old checkpoint reads as offset 0 with no head, so its file is parsed once from byte 0.
        (
            "archived_file",
            "parsed_bytes",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        ("archived_file", "head_hash", "TEXT NOT NULL DEFAULT ''"),
        ("archived_file", "tail_hash", "TEXT NOT NULL DEFAULT ''"),
        // The roles a file was archived with; a checkpoint with other roles is re-read in full.
        ("archived_file", "roles", "TEXT NOT NULL DEFAULT ''"),
        // The revision of the roles a file's rows were written under; see `ROLE_REVISION`.
        (
            "archived_file",
            "role_revision",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        // Not 0 once the file's tool rows are settled: a root's written, a lane's owned by the lane walk. A
        // pre-existing root reads 0 and is parsed once by the backfill. `OWNERS_RECONCILED` also says
        // every row has the header's owner.
        (
            "archived_file",
            "tool_indexed",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        // 1 for a lane's transcript, 0 for a root's, as the checkpoint's header said; NULL on an older row, which the
        // lane-row pass reads once.
        ("archived_file", "lane", "INTEGER"),
        // The turn source the file's last entry continues (the label of its last trigger row), so an append
        // labels its rows as a full read does.
        ("archived_file", "turn", "TEXT NOT NULL DEFAULT 'unknown'"),
        // A tool-call row gains its lane, seat, tool and command; an older row reads NULL there.
        ("session_messages", "lane", "TEXT"),
        ("session_messages", "seat", "TEXT"),
        ("session_messages", "tool", "TEXT"),
        ("session_messages", "command", "TEXT"),
        // The ask record's label on a typed user message; NULL is not yet classified.
        ("session_messages", "decision_label", "TEXT"),
        // The pre-reply entry a typed user message's line was taken out under; NULL when none was recorded.
        ("session_messages", "provenance", "TEXT"),
        // 1 once the pre-reply step's line was looked for on a typed user message and the look settled; 0 on an
        // older row, which the ask record reads as unchecked.
        ("session_messages", "pre_reply_checked", "INTEGER NOT NULL DEFAULT 0"),
        // The gate's sha beside the merged sha of a landings.tsv row; an older row reads NULL.
        ("landing_log", "gated_sha", "TEXT"),
        // A lane's verdict row carries its lane id; a ledger row has none, and the program import
        // rewrites only those.
        ("verdict", "lane", "TEXT"),
        ("review_runs", "head_sha", "TEXT"),
        ("review_runs", "head_revision", "INTEGER NOT NULL DEFAULT 0"),
        // Transcript size ingested from; a no-verdict row whose file grew re-ingests while state lags. NULL on an older row.
        ("review_runs", "transcript_size", "INTEGER"),
        // An ask row gains its outcome columns when opened on a database written before them.
        ("user_asks", "outcome", "TEXT"),
        ("user_asks", "outcome_reason", "TEXT"),
        ("user_asks", "outcome_reply", "TEXT"),
        ("user_asks", "outcome_ms", "INTEGER"),
        // A decision call gains what it decided, not only that it answered: the question, the input
        // it read, how sure it was, what it cost and what the caller did with the answer.
        ("decision_calls", "question", "TEXT"),
        ("decision_calls", "excerpt", "TEXT"),
        ("decision_calls", "probability", "REAL"),
        ("decision_calls", "cost_nano", "INTEGER"),
        ("decision_calls", "effect", "TEXT"),
        // The time a lane first reported READY for its `ready_sha`; NULL on an older row until its transcript is re-read.
        ("lane_runs", "ready_at_ms", "INTEGER"),
    ].into_iter().chain(lane_facts::COLUMNS).chain(job_labels::COLUMNS).collect();
    // The checks below are reads. A database already at this shape returns with no write lock, so a
    // lane-facts write does not queue behind another process's writer.
    let missing_column = |table: &str, column: &str| -> rusqlite::Result<bool> {
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |row| row.get(0),
        )?;
        Ok(count == 0)
    };
    let mut migrate = false;
    for table in ["session_messages", "archived_file"] {
        migrate |= missing_column(table, "source")?;
    }
    for &(table, column, _) in &columns {
        migrate |= missing_column(table, column)?;
    }
    migrate |= missing_column("bakeoff_result", "id")?;
    // Reads archived_file's role_revision, so it runs only once every column is known to exist.
    // A row at mtime -1 is already marked for a full re-read; if its file is gone it stays so, and
    // its text is the only copy.
    // The partial index holds only those rows, so the check reads an empty index once every row is current.
    // The revision is written into both as a literal, so the planner can match them, and into the name,
    // so a new revision builds its own.
    let stale_rows = format!("role_revision < {ROLE_REVISION} AND mtime_ms <> -1");
    let stale_index = format!("archived_file_stale_roles_{ROLE_REVISION}");
    let create_stale_index = format!(
        "CREATE INDEX IF NOT EXISTS {stale_index} ON archived_file(role_revision, mtime_ms) WHERE {stale_rows}"
    );
    if !migrate {
        migrate = conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM archived_file WHERE {stale_rows})"),
            [],
            |row| row.get(0),
        )?;
    }
    let has_index = |name: &str| -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
            params![name],
            |row| row.get(0),
        )
    };
    for name in [
        "lane_runs_transcript",
        "lane_runs_session",
        "lane_runs_parent",
        "lane_runs_progress",
        "lane_runs_ask",
        "lane_runs_issue",
        "archived_file_tool_pending",
        "archived_file_pending_path",
        "archived_file_session",
        "session_messages_ask_pending",
        "session_messages_ask_line",
        "session_messages_nz_time",
        "session_messages_tool_lane",
        "verdict_lane",
        "review_runs_session_key",
        "user_asks_prompts_removed",
    ] {
        migrate |= !has_index(name)?;
    }
    let has_backup_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master \
         WHERE type = 'table' AND name = 'lane_runs_twins_backup')",
        [],
        |row| row.get(0),
    )?;
    if has_backup_table {
        migrate |= !has_index("lane_runs_twins_backup_lane")?;
    }
    if !migrate && has_index(&stale_index)? {
        return Ok(conn);
    }
    // With only the stale-rows index missing the archive is usable as it is, so this never waits for the
    // write lock: one try, and a held lock leaves the index to a later open. Readers and passive WAL
    // checkpoints do not hold that lock. The index is built by the first open that finds it free (no
    // writer and no full, restart or truncate checkpoint); if every open finds it held, it stays
    // unbuilt and each open scans archived_file for stale rows.
    if !migrate {
        conn.busy_timeout(Duration::ZERO)?;
        let created = conn.execute(&create_stale_index, []);
        conn.busy_timeout(busy_timeout)?;
        return match created {
            Err(error) if error.sqlite_error_code() != Some(rusqlite::ErrorCode::DatabaseBusy) => {
                Err(error.into())
            }
            _ => Ok(conn),
        };
    }
    // Re-cap before the migration's lock wait from the budget still remaining, so the schema batch
    // above and this wait share the one timeout instead of each spending a fresh full one.
    conn.busy_timeout(busy_timeout.saturating_sub(opened_at.elapsed()))?;
    // A READY row written before `ready_at_ms` has no time, so its transcript is re-read once, with the reset
    // `ROLE_REVISION` uses. Only a plain file that still exists is reset: a transcript the sweep compressed to
    // `.zst` or that vanished keeps its checkpoint (a reset would read the whole .zst again).
    // Each reset commits alone, so the lock does not grow with the lanes. The ALTER below adds the column only
    // after all of them: its absence marks the reset as due, so a crash part way repeats it on the next open.
    if missing_column("lane_runs", "ready_at_ms")? {
        let transcripts: Vec<String> = conn
            .prepare("SELECT DISTINCT transcript FROM lane_runs WHERE ready_sha IS NOT NULL")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for path in transcripts {
            if !Path::new(&path).exists() {
                continue;
            }
            let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
            let locked = Instant::now();
            tx.execute(RESET_UNOUTCOMED, params![path])?;
            commit_then_leave_gap(tx, locked)?;
        }
    }
    // The migration holds the write lock from the check to the alter, so two processes opening a
    // pre-column database at once cannot both run the ALTER (the second would fail with a
    // duplicate column). Rows the column gains read as `frank` through the DEFAULT.
    let tx = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
    for table in ["session_messages", "archived_file"] {
        let has_source: i64 = tx.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = 'source'",
            params![table],
            |row| row.get(0),
        )?;
        if has_source == 0 {
            tx.execute(
                &format!("ALTER TABLE {table} ADD COLUMN source TEXT NOT NULL DEFAULT 'frank'"),
                [],
            )?;
        }
    }
    for &(table, column, kind) in &columns {
        let has_column: i64 = tx.query_row(
            "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |row| row.get(0),
        )?;
        if has_column == 0 {
            tx.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {kind}"),
                [],
            )?;
        }
    }
    if missing_column("bakeoff_result", "id")? {
        bakeoff::declare_ids(&tx)?;
    }
    // mtime -1 marks the file changed, and offset 0 makes its read a full one, so insert_rows relabels
    // its custom rows.
    tx.execute(
        "UPDATE archived_file SET mtime_ms = -1, parsed_bytes = 0, head_hash = '', tail_hash = '' \
         WHERE role_revision < ?1",
        params![ROLE_REVISION],
    )?;
    // After the ALTERs: on a database that predates the columns, the ALTER adds them, so an index
    // on one cannot be in the DDL batch above.
    tx.execute(&create_stale_index, [])?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS lane_runs_transcript ON lane_runs(transcript)",
        [],
    )?;
    // The orphan query and upsert_lane's session delete look a lane row up by session.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS lane_runs_session ON lane_runs(session_id)",
        [],
    )?;
    // The walk from a job down to every lane under it (`job_labels`) looks rows up by parent.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS lane_runs_parent ON lane_runs(parent)",
        [],
    )?;
    // The progress section reads every lane run in run order, which this index serves with no sort and
    // no table read; the open-asks query reads the runs that carry an ask. Both name only columns the
    // base table or the ALTERs above give every archive.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS lane_runs_progress ON lane_runs(started_ms, updated_at_ms, lane, parent, label, unit, state, source, ready_sha, landed, landed_sha, landed_at_ms, head, gate_status, gated_sha, land_status, report_routine, report_blocked)",
        [],
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS lane_runs_ask ON lane_runs(ask) WHERE ask IS NOT NULL",
        [],
    )?;
    // issue_lanes reads the lanes whose `issue` is one of the requested numbers. `issue IN (...)` implies
    // `issue IS NOT NULL`, so the partial index serves that query.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS lane_runs_issue ON lane_runs(issue) WHERE issue IS NOT NULL",
        [],
    )?;
    let has_backup_table: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master \
         WHERE type = 'table' AND name = 'lane_runs_twins_backup')",
        [],
        |row| row.get(0),
    )?;
    if has_backup_table {
        tx.execute(
            "CREATE INDEX IF NOT EXISTS lane_runs_twins_backup_lane ON lane_runs_twins_backup(lane)",
            [],
        )?;
    }
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS archived_file_tool_pending ON archived_file(source) WHERE tool_indexed = 0;
         CREATE INDEX IF NOT EXISTS archived_file_pending_path ON archived_file(path, source, workspace, size) WHERE tool_indexed = 0;
         CREATE INDEX IF NOT EXISTS archived_file_session ON archived_file(session_id)",
    )?;
    tx.execute(
        "CREATE INDEX IF NOT EXISTS session_messages_ask_pending ON session_messages(timestamp_ms) \
         WHERE role = 'user' AND decision_label IS NULL",
        [],
    )?;
    // word_lanes reads the first user message of each lane whose text has an `ask: ` line, from a window of time.
    // Its query has this predicate (issue_lanes.rs), so the planner reads only those messages from the window.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS session_messages_ask_line ON session_messages(timestamp_ms, session_file) \
         WHERE role = 'user' AND lane IS NOT NULL AND instr(char(10) || text, char(10) || 'ask: ') > 0",
        [],
    )?;
    // The live view of the user's messages filters on `nz_time`, which is this exact expression of
    // timestamp_ms with the view's +13 hours. The view is not created in code, so the index must
    // match its text; with it the planner seeks a day instead of scanning session_messages.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS session_messages_nz_time ON session_messages(datetime(timestamp_ms/1000,'unixepoch','+13 hours'))",
        [],
    )?;
    // regress.py's load_frank_fanout runs SELECT DISTINCT lane FROM session_messages WHERE
    // tool IN ('task','inspect_many') AND lane IS NOT NULL, which otherwise scans session_messages.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS session_messages_tool_lane ON session_messages(tool, lane) \
         WHERE tool IN ('task', 'inspect_many') AND lane IS NOT NULL",
        [],
    )?;
    // The verifier backfill deletes and checks a lane's verdict row by lane on every pass.
    tx.execute(
        "CREATE INDEX IF NOT EXISTS verdict_lane ON verdict(lane)",
        [],
    )?;
    // Once per database: clears the review rows older builds left under a `session:` name, and this index marks it done.
    let cleaned: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'review_runs_session_key')",
        [],
        |row| row.get(0),
    )?;
    if !cleaned {
        delete_left_behind_reviews(&tx)?;
        tx.execute(
            "CREATE INDEX review_runs_session_key ON review_runs(run_key) WHERE run_key LIKE 'session:%'",
            [],
        )?;
    }
    // Once per database: takes the ask rounds and the failure classifier's prompts older builds read as typed out of
    // the asks, and this index, which holds no row, marks it done. The marker is new so that archives which already
    // carry the old `user_asks_rounds_removed` marker run it too.
    if !has_index("user_asks_prompts_removed")? {
        tx.execute_batch(asks::REMOVE_ROUNDS)?;
        tx.execute("CREATE INDEX user_asks_prompts_removed ON user_asks(id) WHERE id IS NULL", [])?;
    }
    tx.commit()?;
    Ok(conn)
}

/// Opens the derived session archive connection: the same as `open`, then sets WAL
/// `synchronous=NORMAL` for the derived rows built from the session transcripts. Connections that
/// write non-derived rows (redaction tombstones and their hashes, cold catalog) keep SQLite's
/// default `FULL` by using `open`; the archive pass raises its derived connection to `FULL` around
/// the non-derived prune, path re-key and incremental vacuum (`with_full_durability`).
pub fn open_derived(path: &Path, busy_timeout_ms: u64) -> anyhow::Result<Connection> {
    let conn = open(path, busy_timeout_ms)?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(conn)
}

/// Runs `writes` with SQLite's default `synchronous=FULL`, then puts the connection back at the
/// derived `NORMAL` level `open_derived` sets. The prune floor/mark and the incremental vacuum are
/// not derived from the transcripts, so they commit at `FULL` like `open`; the derived rows of the
/// pass keep `NORMAL`.
fn with_full_durability<T>(
    conn: &Connection,
    writes: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    conn.pragma_update(None, "synchronous", "FULL")?;
    let result = writes();
    let restored = conn.pragma_update(None, "synchronous", "NORMAL");
    let value = result?;
    restored?;
    Ok(value)
}

/// A session file whose mtime or size differs from its checkpoint.
struct Candidate {
    source: String,
    root: PathBuf,
    path: PathBuf,
    /// The path its rows and checkpoint are filed under: `path`, or the plain path of a `.jsonl.zst`
    /// whose plain form the archive holds.
    key: PathBuf,
    mtime_ms: i64,
    size: i64,
}

/// A copy's place in the dedup order: newest mtime, then largest size, then smallest path. The
/// greatest rank is the copy to keep.
fn copy_rank(mtime_ms: i64, size: i64, path: &Path) -> (i64, i64, Reverse<&Path>) {
    (mtime_ms, size, Reverse(path))
}

/// Writes the new entries of every session file under each source root, in order, then the model
/// calls of the metrics database at `metrics_db`. Only rows whose role is in `roles` are written.
///
/// One session can sit in several files (a donor snapshot beside its live copy). Each session keeps
/// one copy: the newest by mtime, then the largest, then the smallest path. A copy already
/// archived is the incumbent and wins an exact tie, so a rerun writes nothing.
pub fn archive(conn: &Connection, inputs: &Inputs, now_ms: i64) -> anyhow::Result<Report> {
    let Inputs {
        sources,
        roles,
        metrics_db,
        doc_roots,
        program,
        master_repo,
        claim_repos,
        landings_file,
        agent_dir,
        bakeoff_vault,
        data_dir,
        lanes,
        reviewer_seat,
        wait_log,
        verifier_seat,
        backfill_bytes,
        report_page_bytes,
        playbook_of,
    } = inputs;
    let mut report = Report::default();
    let walk_started = Instant::now();
    // A lane row with no outcome predates the column; the reset makes the walk parse its transcript again.
    if let Err(error) = reset_unoutcomed(conn, inputs, &mut report) {
        report
            .warnings
            .push(format!("lane outcome backfill: {error:#}"));
    }
    let mut headers = load_candidate_headers(conn)?;
    let mut walked = Vec::new();
    let mut candidates = Vec::new();
    for source in sources {
        // A file is keyed by its path, so one root reached through two spellings (`/tmp` and
        // `/private/tmp`, a symlinked project) must walk as one path or every message is archived
        // twice.
        let root = fs::canonicalize(&source.root).unwrap_or_else(|_| source.root.clone());
        let mut files = Vec::new();
        walk(&root, &mut files, &mut report);
        files.sort();
        for path in &files {
            if let Some(cached) = headers.get_mut(path.to_string_lossy().as_ref()) {
                cached.listed = true;
            }
            // A `.zst` beside its plain file is a copy of it: the plain file is the transcript.
            let plain = plain_path(path);
            if plain != *path && files.binary_search(&plain).is_ok() {
                report.skipped.deduplicated.note(path);
                continue;
            }
            let path = path.clone();
            if let Some(candidate) = changed_file(conn, &source.name, &root, path, &mut report)? {
                candidates.push(candidate);
            }
        }
        walked.push(root);
    }
    // End the listing pass: directories this pass did not visit drop out of the cache.
    listing::end_pass();

    let mut best: BTreeMap<String, (SessionHeader, Candidate)> = BTreeMap::new();
    let mut read_headers = Vec::new();
    for candidate in candidates {
        let cached = headers
            .get(candidate.path.to_string_lossy().as_ref())
            .filter(|cached| cached.mtime_ms == candidate.mtime_ms && cached.size == candidate.size)
            .and_then(|cached| parse_header(&cached.line));
        let found = match cached {
            Some(header) => Ok(Some(header)),
            None => header_with_line(&candidate.path).map(|read| {
                read.map(|(header, line)| {
                    let path = candidate.path.to_string_lossy().into_owned();
                    read_headers.push((path, candidate.mtime_ms, candidate.size, line));
                    header
                })
            }),
        };
        let header = match found {
            Ok(Some(header)) => header,
            Ok(None) => {
                report
                    .warnings
                    .push(format!("{}: no session header", candidate.path.display()));
                report.skipped.no_header.note(&candidate.path);
                mark_headerless(conn, &candidate)?;
                continue;
            }
            Err(error) => {
                report
                    .warnings
                    .push(format!("{}: {error:#}", candidate.path.display()));
                report.skipped.unreadable.note(&candidate.path);
                continue;
            }
        };
        let beats = best.get(&header.id).is_none_or(|(_, kept)| {
            copy_rank(candidate.mtime_ms, candidate.size, &candidate.path)
                > copy_rank(kept.mtime_ms, kept.size, &kept.path)
        });
        if beats {
            let session = header.id.clone();
            if let Some((_, old)) = best.insert(session, (header, candidate)) {
                report.skipped.deduplicated.note(&old.path);
            }
        } else {
            report.skipped.deduplicated.note(&candidate.path);
        }
    }
    store_candidate_headers(conn, &read_headers, &headers, &walked)?;

    // Every incumbent is read before the first write, so each copy is ranked against the archive as it stood at the
    // start of the pass, even when a path reused by another session id was written earlier in this loop.
    let incumbents = {
        // One read transaction, so every incumbent comes from the same snapshot of the archive.
        let snapshot = conn.unchecked_transaction()?;
        best.keys()
            .map(|session| Ok::<_, anyhow::Error>((session.clone(), incumbent(&snapshot, session)?)))
            .collect::<anyhow::Result<BTreeMap<String, Option<Stored>>>>()?
    };
    let lane_by_path = lanes_by_transcript(lanes);
    let mut pending = Pending::new();
    let mut passed_over = Vec::new();
    for (session, (header, candidate)) in &best {
        let beats_incumbent = incumbents[session].as_ref().is_none_or(|incumbent| {
            candidate.mtime_ms > incumbent.mtime_ms
                || (candidate.mtime_ms == incumbent.mtime_ms && candidate.size > incumbent.size)
        });
        if beats_incumbent {
            let named = header_naming_lane(header, &candidate.path, &lane_by_path);
            archive_file(conn, candidate, named.as_ref().unwrap_or(header), roles, now_ms,
                         &mut pending, &mut report)?;
        } else {
            report.skipped.deduplicated.note(&candidate.path);
            passed_over.push(session.clone());
        }
    }
    // The stored copy's lane row stands: a copy that lost to it must not rewrite that row.
    for session in &passed_over {
        best.remove(session);
    }
    report.phases.walk = walk_started.elapsed().as_millis() as u64;
    let lane_rows_started = Instant::now();
    archive_lanes(conn, &best, lanes, reviewer_seat, wait_log.as_deref(), now_ms, *playbook_of, *backfill_bytes, *report_page_bytes, &pending, &mut report)?;
    let source_names: Vec<&str> = sources.iter().map(|source| source.name.as_str()).collect();
    backfill_root_tool_rows(conn, &source_names, *backfill_bytes, &mut report)?;
    match backfill_lane_facts(conn, *playbook_of, *backfill_bytes, &mut report) {
        Ok(numbered) => report.issues_numbered = numbered,
        Err(error) => lose_or_warn(&mut report, "lane facts", &error),
    }
    if let Err(error) = store_run_windows(conn, lanes) {
        lose_or_warn(&mut report, "lane run windows", &error.into());
    }
    match backfill_review_runs(conn, reviewer_seat) {
        Ok((ingested, failures)) => {
            report.review_runs_ingested = ingested;
            // One bad lane doesn't end the pass; warned by name (`run`: lock/constraint = lost).
            for (lane, error) in failures {
                match LostCause::of_error(&error) {
                    Some(cause) => push_lost(&mut report.lost,
                        format!("review_runs upsert (lane {lane})"), cause),
                    None => report.warnings.push(format!("review runs (lane {lane}): {error:#}")),
                }
            }
        }
        Err(error) => lose_or_warn(&mut report, "review runs", &error),
    }
    if let Err(error) = backfill_lane_verdicts(conn, verifier_seat, data_dir.as_deref(), None) {
        lose_or_warn(&mut report, "lane verdicts", &error);
    }
    let write_granted = write_granted_ids(lanes);
    if let Err(error) = backfill_lane_reports(conn, *report_page_bytes, &write_granted, None) {
        lose_or_warn(&mut report, "lane reports", &error);
    }
    if let Err(error) = backfill_ready_shas(conn, &write_granted) {
        lose_or_warn(&mut report, "lane ready shas", &error);
    }
    report.phases.lane_rows = lane_rows_started.elapsed().as_millis() as u64;
    // Each tail step reads a file that is not a session; one that cannot be read is a warning, so
    // a corrupt metrics database or a missing TSV never costs the messages above.
    let usage_started = Instant::now();
    archive_usage(conn, metrics_db, &mut report);
    report.phases.usage = usage_started.elapsed().as_millis() as u64;
    let docs_started = Instant::now();
    // One claim set per `docRoots`: nested/duplicate roots can't flip a row's label.
    let mut claimed = HashSet::new();
    for root in doc_roots {
        let stored = if doc_tables::is_table(root) {
            doc_tables::archive_table(conn, root, &mut report)
        } else {
            archive_docs(conn, root, Some(&mut claimed), now_ms, &mut report)
        };
        if let Err(error) = stored {
            lose_or_warn(&mut report, &format!("documents under {}", root.display()), &error);
        }
    }
    report.phases.docs = docs_started.elapsed().as_millis() as u64;
    if let Some(sources) = program {
        let program_started = Instant::now();
        let imported = program_import::import(conn, sources);
        report.phases.program_tables = program_started.elapsed().as_millis() as u64;
        match imported {
            Ok(imported) => {
                report.warnings.extend(imported.warnings.iter().cloned());
                report.program = Some(imported);
            }
            Err(error) => report.warnings.push(format!("program tables: {error:#}")),
        }
    }
    // Builds/gate/capacity go to the agent data dir, whatever `program.store`/`archivePath` hold.
    let tsv_started = Instant::now();
    if let Some(data) = data_dir {
        // No build log: keep the table (it follows the file; a shared archive holds others' rows).
        if data.join("builds.tsv").is_file() {
            match program_import::read_builds(data)
                .and_then(|builds| archive_builds(conn, &builds)) {
                Ok(written) => report.builds_added = written,
                Err(error) => report.warnings.push(format!("builds: {error:#}")),
            }
        }
        match checkpoint::archive_gate_steps(conn, &data.join("gate-steps.tsv")) {
            Ok(added) => report.gate_steps_added = added,
            Err(error) => report.warnings.push(format!("gate steps: {error:#}")),
        }
        match checkpoint::archive_capacity(conn, &data.join("capacity.tsv")) {
            Ok(written) => report.capacity_samples_added = written,
            Err(error) => report.warnings.push(format!("capacity samples: {error:#}")),
        }
    }
    if let Some(file) = landings_file {
        match checkpoint::archive_landing_log(conn, file) {
            Ok(added) => report.landing_log_added = added,
            Err(error) => report.warnings.push(format!("landings {}: {error:#}", file.display())),
        }
    }
    if let Some(vault) = bakeoff_vault {
        let (added, removed) = bakeoff::archive_bakeoff_results(conn, agent_dir, vault, &mut report);
        report.bakeoff_results_added = added;
        report.bakeoff_results_removed = removed;
    }
    bakeoff::archive_model_comparison_tags(conn, &mut report);
    report.phases.tsv_imports = tsv_started.elapsed().as_millis() as u64;
    let lane_outcomes_started = Instant::now();
    if let Err(error) = conn.execute_batch(&format!("{MARK_LANDED};{}", lane_facts::COPY_LANE_FACTS)) {
        report.warnings.push(format!("lane landings: {error:#}"));
    }
    if let Err(error) = conn.execute(FILL_JUDGE_UNITS, params![reviewer_seat, verifier_seat]) {
        report.warnings.push(format!("judge units: {error:#}"));
    }
    if let Err(error) = conn.execute(FILL_PARENT_UNITS, []) {
        report.warnings.push(format!("parent units: {error:#}"));
    }
    if let Some((repo, trunk)) = master_repo {
        if let Err(error) = mark_master_landed_by_ancestry(conn, repo, trunk) {
            report.warnings.push(format!("landed by ancestry {}: {error:#}", repo.display()));
        }
        if let Err(error) = mark_foreign_landed_by_ancestry(conn, repo, &mut report.warnings) {
            report.warnings.push(format!("landed by ancestry in other checkouts: {error:#}"));
        }
    }
    if let Err(error) = derive_outcomes(conn, master_repo.as_ref().map(|(repo, _)| repo.as_path()), claim_repos) {
        report.warnings.push(format!("lane outcomes: {error:#}"));
    }
    // After every landing and failure this pass can find is on `lane_runs`.
    let repos: Vec<PathBuf> = master_repo.iter().map(|(repo, _)| repo.clone()).chain(claim_repos.iter().cloned()).collect();
    let label_inputs = job_labels::LabelInputs {
        metrics_db,
        repos: &repos,
        trunk: master_repo.as_ref().map(|(_, trunk)| trunk.as_str()),
    };
    if let Err(error) = job_labels::label_changed_jobs(conn, now_ms, &label_inputs, *backfill_bytes, &mut report) {
        lose_or_warn(&mut report, "job labels", &error);
    }
    report.phases.lane_outcomes = lane_outcomes_started.elapsed().as_millis() as u64;
    Ok(report)
}

/// Everything one archive pass reads besides the session roots.
pub struct Inputs {
    pub sources: Vec<SourceRoot>,
    pub roles: Vec<String>,
    pub metrics_db: PathBuf,
    /// Directories whose `*.md` files are archived as documents, and `.tsv` files whose rows are. The
    /// entry's own name is the documents' `source`.
    pub doc_roots: Vec<PathBuf>,
    /// The orchestration store and repo `metrics::program` imports. `None` imports nothing, so the
    /// program tables keep what an earlier run wrote.
    pub program: Option<program_import::Sources>,
    /// The checkout (`program.repo`, or the daemon's cwd when unset) and its trunk ref (`frank_settings::land::trunk_ref`)
    /// a READY sha must reach to count as landed. `None` marks by the landing log alone. A row whose `target_repo` is
    /// another checkout on this machine is judged against that checkout's own `origin/HEAD` instead.
    pub master_repo: Option<(PathBuf, String)>,
    /// The claim repos a READY sha may resolve in (`task.claimRepos`), in order. `derive_outcomes` names
    /// the first one that holds a sha the master repo does not, as the lane's `pushed_to`.
    pub claim_repos: Vec<PathBuf>,
    pub landings_file: Option<PathBuf>,
    /// The agent dir the bake-off file list (`config/bakeoff-files.toml`) is read under.
    pub agent_dir: PathBuf,
    /// The vault root the bake-off TSVs are read under: the `vault=PATH` on the command line, else the checkout's
    /// first existing `NOTES_DIRS` folder. `None` imports none.
    pub bakeoff_vault: Option<PathBuf>,
    /// The agent data dir the writers put `builds.tsv`, `gate-steps.tsv` and `capacity.tsv` in
    /// (`<agent dir>/data`). `None` imports none of the three.
    pub data_dir: Option<PathBuf>,
    /// The lanes the caller knows, matched to transcripts by path. Empty names no lane, and the lane
    /// comes from the spawn ledger or falls back to `session:<session id>`.
    pub lanes: Vec<LaneRecord>,
    /// The seat name `lanes.reviewSeat` configures; a child on it counts as a reviewer.
    pub reviewer_seat: String,
    /// The wait.log a lane's build-slot waits are read from. `None` leaves those waits unknown.
    pub wait_log: Option<PathBuf>,
    /// The seat name `lanes.verifierSeat` configures; a child on it counts as a verifier.
    pub verifier_seat: String,
    /// Most bytes of pre-existing root transcripts one pass parses for their tool rows
    /// (`sessionSearch.backfillBytesPerPass`). The first pending file is always parsed.
    pub backfill_bytes: u64,
    /// Most bytes of a lane's report the archive stores (`lanes.reportPageBytes`); 0 stores it whole.
    pub report_page_bytes: usize,
    /// Reads a brief's playbook name from its first user text.
    pub playbook_of: fn(&str) -> Option<String>,
}

/// The best archived copy of one session: the copy a rerun keeps when no newer one turns up.
fn incumbent(conn: &Connection, session: &str) -> anyhow::Result<Option<Stored>> {
    let mut statement = conn.prepare_cached(
        "SELECT mtime_ms, size, path FROM archived_file WHERE session_id = ?1",
    )?;
    let rows = statement.query_map([session], |row| {
        Ok(Stored {
            mtime_ms: row.get(0)?,
            size: row.get(1)?,
            path: PathBuf::from(row.get::<_, String>(2)?),
        })
    })?;
    let mut best: Option<Stored> = None;
    for row in rows {
        let stored = row?;
        let beats = best.as_ref().is_none_or(|kept| {
            copy_rank(stored.mtime_ms, stored.size, &stored.path)
                > copy_rank(kept.mtime_ms, kept.size, &kept.path)
        });
        if beats {
            best = Some(stored);
        }
    }
    Ok(best)
}

/// A copy `archived_file` holds.
struct Stored {
    mtime_ms: i64,
    size: i64,
    path: PathBuf,
}

// A count that starts past the deadline fails, so a bounded read keeps the budget its caller set.
pub fn totals(conn: &Connection, deadline: Option<Instant>) -> anyhow::Result<Totals> {
    let count = |table: &str| -> anyhow::Result<i64> {
        if deadline.is_some_and(|at| Instant::now() >= at) {
            bail!("the time budget ran out before {table} was counted");
        }
        Ok(conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })?)
    };
    Ok(Totals {
        files: count("archived_file")?,
        messages: count("session_messages")?,
        usage_events: count("usage_events")?,
        docs: count("doc")? + doc_tables::row_count(conn)?,
        landing_log: count("landing_log")?,
        lane_runs: usize::try_from(count("lane_runs")?).unwrap_or(0),
        review_runs: usize::try_from(count("review_runs")?).unwrap_or(0),
    })
}

/// Collects every session file under `dir`, at any depth, without following symlinks. A directory
/// that cannot be read is a warning, not a failure, so one bad folder does not stop the archive.
fn walk(dir: &Path, files: &mut Vec<PathBuf>, report: &mut Report) {
    let Some(entries) = listing::listing(dir, report) else {
        return;
    };
    for entry in entries.iter() {
        let path = &entry.path;
        if entry.kind.is_symlink() {
            if entry.jsonl {
                report.files_seen += 1;
                report.skipped.symlink.note(path);
            } else if path.is_dir() {
                report.skipped.unreadable_dir.note(path);
            }
        } else if entry.kind.is_dir() {
            walk(path, files, report);
        } else if entry.kind.is_file() && entry.jsonl {
            report.files_seen += 1;
            files.push(path.clone());
        }
    }
}

/// The transcript a nested file hangs off: `<dir>/<name>.jsonl` beside the folder `<dir>/<name>/` that
/// holds `file`. The donor writes a subagent transcript into a folder named after its parent session,
/// and Frank's `task` children sit the same way. `None` when `file` is not inside a folder under `root`.
fn parent_transcript(root: &Path, file: &Path) -> Option<PathBuf> {
    let within = file.strip_prefix(root).ok()?;
    if within.components().count() < 2 {
        return None;
    }
    let dir = file.parent()?;
    let parent = dir
        .parent()?
        .join(format!("{}.jsonl", dir.file_name()?.to_str()?));
    resolve_transcript(&parent)
}

/// The source root for a writer handed one file and no root: the directory of the outermost parent
/// transcript the file hangs off (`parent_transcript`), or the file's own directory when it is not
/// nested. `workspace` under it names what a pass names.
fn file_root(path: &Path) -> anyhow::Result<PathBuf> {
    let mut top = path.to_path_buf();
    while let Some(parent) = parent_transcript(Path::new("/"), &top) {
        top = parent;
    }
    top.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", path.display()))
}

/// The first directory under `root` on the file's path, or `root`'s own name for a file directly in
/// `root`.
fn workspace(root: &Path, file: &Path) -> String {
    if let Some(parent) = parent_transcript(root, file) {
        return workspace(root, &parent);
    }
    let within = file.strip_prefix(root).unwrap_or(file);
    let name = if within.components().count() == 1 {
        root.file_name()
    } else {
        within.components().next().map(|part| part.as_os_str())
    };
    name.map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The first pass over one file: a file whose mtime and size match its checkpoint is not a
/// candidate, nor is a `.jsonl.zst` whose plain file was archived before the sweep compressed it. A
/// headerless file unchanged since its last read is not read again. Mtime and size are
/// read before the file is opened, so a file that grows while it is read is read again on the next
/// run.
fn changed_file(
    conn: &Connection,
    source: &str,
    root: &Path,
    path: PathBuf,
    report: &mut Report,
) -> anyhow::Result<Option<Candidate>> {
    let meta = match fs::metadata(&path) {
        Ok(meta) => meta,
        Err(error) => {
            report.warnings.push(format!("{}: {error}", path.display()));
            report.skipped.unreadable.note(&path);
            return Ok(None);
        }
    };
    let mtime_ms = modified_ms(&meta);
    let size = i64::try_from(meta.len())?;
    if is_checkpointed(conn, &path, mtime_ms, size)? || archived_before_compression(conn, &path, mtime_ms)? {
        report.files_current += 1;
        return Ok(None);
    }
    if is_headerless(conn, &path, mtime_ms, size)? {
        report.files_current += 1;
        return Ok(None);
    }
    let key = archive_key(conn, &path)?;
    Ok(Some(Candidate {
        source: source.to_owned(),
        root: root.to_path_buf(),
        path,
        key,
        mtime_ms,
        size,
    }))
}

/// The path the archive files the transcript at `path` under, so `x.jsonl` and `x.jsonl.zst` are one
/// transcript and a read of either replaces or skips the rows the other wrote. That is the plain path,
/// except for a `.jsonl.zst` whose plain form was never archived. Rows a `.jsonl.zst` got first are
/// moved to the plain path once the plain file is back (a writer rehydrated it).
fn archive_key(conn: &Connection, path: &Path) -> anyhow::Result<PathBuf> {
    let plain = plain_path(path);
    let held = |file: &str| -> rusqlite::Result<bool> {
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM archived_file WHERE path = ?1)")?
            .query_row(params![file], |row| row.get(0))
    };
    let plain_file = plain.to_string_lossy().into_owned();
    if held(&plain_file)? {
        return Ok(plain);
    }
    if plain != path {
        return Ok(path.to_path_buf());
    }
    let zst = format!("{plain_file}.zst");
    if held(&zst)? {
        rekey_rehydrated(conn, &zst, &plain_file)?;
    }
    Ok(plain)
}

/// Files everything held under `zst` under `plain`, in one transaction. Nothing is held under `plain` yet.
fn rekey_rehydrated(conn: &Connection, zst: &str, plain: &str) -> rusqlite::Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for sql in [
        "UPDATE session_messages SET session_file = ?2 WHERE session_file = ?1",
        "UPDATE archived_file SET path = ?2 WHERE path = ?1",
        "UPDATE lane_runs SET transcript = ?2 WHERE transcript = ?1",
    ] {
        tx.execute(sql, params![zst, plain])?;
    }
    // Made by the first redaction, so a database may not hold it.
    let redactions: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'redacted_message')",
        [],
        |row| row.get(0),
    )?;
    if redactions {
        tx.execute(
            "UPDATE OR IGNORE redacted_message SET session_file = ?2 WHERE session_file = ?1",
            params![zst, plain],
        )?;
    }
    tx.commit()
}

/// Whether `path` is checkpointed at exactly this mtime and size.
fn is_checkpointed(
    conn: &Connection,
    path: &Path,
    mtime_ms: i64,
    size: i64,
) -> anyhow::Result<bool> {
    let unchanged = conn
        .prepare_cached("SELECT mtime_ms = ?2 AND size = ?3 FROM archived_file WHERE path = ?1")?
        .query_row(params![path.to_string_lossy(), mtime_ms, size], |row| {
            row.get::<_, bool>(0)
        })
        .optional()?;
    Ok(unchanged == Some(true))
}

/// Whether `path` is a `.jsonl.zst` whose plain path holds a current checkpoint. The sweep keeps the mtime
/// and changes the size, so the mtime alone decides; a plain file left pending holds another one.
fn archived_before_compression(conn: &Connection, path: &Path, mtime_ms: i64) -> anyhow::Result<bool> {
    let plain = plain_path(path);
    if plain == path {
        return Ok(false);
    }
    let stored = conn
        .prepare_cached("SELECT mtime_ms FROM archived_file WHERE path = ?1")?
        .query_row(params![plain.to_string_lossy()], |row| row.get::<_, i64>(0))
        .optional()?;
    Ok(stored == Some(mtime_ms))
}

/// Whether `path` is recorded as headerless at exactly this mtime and size.
fn is_headerless(conn: &Connection, path: &Path, mtime_ms: i64, size: i64) -> anyhow::Result<bool> {
    let unchanged = conn
        .prepare_cached("SELECT mtime_ms = ?2 AND size = ?3 FROM headerless_file WHERE path = ?1")?
        .query_row(params![path.to_string_lossy(), mtime_ms, size], |row| {
            row.get::<_, bool>(0)
        })
        .optional()?;
    Ok(unchanged == Some(true))
}

fn mark_headerless(conn: &Connection, candidate: &Candidate) -> anyhow::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO headerless_file (path, mtime_ms, size) VALUES (?1, ?2, ?3)",
        params![
            candidate.path.to_string_lossy(),
            candidate.mtime_ms,
            candidate.size
        ],
    )?;
    Ok(())
}

/// A `candidate_header` row, and whether this pass's walk listed its path.
struct CachedHeader {
    mtime_ms: i64,
    size: i64,
    line: String,
    listed: bool,
}

fn load_candidate_headers(conn: &Connection) -> anyhow::Result<HashMap<String, CachedHeader>> {
    let mut statement = conn.prepare_cached("SELECT path, mtime_ms, size, line FROM candidate_header")?;
    let rows = statement.query_map([], |row| {
        let cached = CachedHeader {
            mtime_ms: row.get(1)?,
            size: row.get(2)?,
            line: row.get(3)?,
            listed: false,
        };
        Ok((row.get(0)?, cached))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Writes the header lines this pass read, as `(path, mtime_ms, size, line)`, and drops the rows under a
/// walked root whose path the walk did not list. Takes no write lock when there is neither.
fn store_candidate_headers(
    conn: &Connection,
    read: &[(String, i64, i64, String)],
    cached: &HashMap<String, CachedHeader>,
    walked: &[PathBuf],
) -> anyhow::Result<()> {
    let gone: Vec<&String> = cached
        .iter()
        .filter(|(path, row)| !row.listed && walked.iter().any(|root| Path::new(path).starts_with(root)))
        .map(|(path, _)| path)
        .collect();
    if read.is_empty() && gone.is_empty() {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for (path, mtime_ms, size, line) in read {
        tx.prepare_cached(
            "INSERT OR REPLACE INTO candidate_header (path, mtime_ms, size, line) VALUES (?1, ?2, ?3, ?4)",
        )?
        .execute(params![path, mtime_ms, size, line])?;
    }
    for path in gone {
        tx.prepare_cached("DELETE FROM candidate_header WHERE path = ?1")?
            .execute([path])?;
    }
    tx.commit()?;
    Ok(())
}

/// The session header of `path`: the first line that is neither blank nor foreign preamble (the
/// lines `store.rs`'s lenient reader skips). `None` when that line is not a `session` header. Only
/// the first 64 KiB of the file is read.
fn session_header(path: &Path) -> anyhow::Result<Option<SessionHeader>> {
    Ok(header_with_line(path)?.map(|(header, _)| header))
}

/// `line` as a session header, or `None` when it is not one.
fn parse_header(line: &str) -> Option<SessionHeader> {
    serde_json::from_str::<SessionHeader>(line)
        .ok()
        .filter(|header| header.kind == "session")
}

/// `session_header`, with the line the header was parsed from.
fn header_with_line(path: &Path) -> anyhow::Result<Option<(SessionHeader, String)>> {
    // One byte past the window: the `>` test below then separates a file that ends exactly at
    // the window from one that runs past it, as the full read did.
    let mut head = read_transcript_prefix(path, HEADER_BYTES + 1)?;
    if head.len() as u64 > HEADER_BYTES {
        // The file runs past the window, which may cut its last line: only a line that ends inside it is a header.
        head.truncate(HEADER_BYTES as usize);
        head.truncate(
            head.iter()
                .rposition(|&byte| byte == b'\n')
                .map_or(0, |end| end + 1),
        );
    }
    for raw in head.split(|&byte| byte == b'\n') {
        let line = String::from_utf8_lossy(raw);
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || is_foreign_preamble(line) {
            continue;
        }
        return Ok(parse_header(line).map(|header| (header, line.to_owned())));
    }
    Ok(None)
}

/// Writes the entries of `path` whose role is in `roles` and that the archive does not hold yet, in
/// one transaction with the file's checkpoint. The checkpoint is written even when no row is, so a
/// file with only unlisted roles is not read again until it changes. An entry is known by its id,
/// not its position: a rewrite can shorten the file, and the next turns reuse its positions. A full read of
/// a shortened file moves the rows of the entries it dropped to `session_messages_dropped` (`drop_rows_not_in`). A file whose checkpoint still describes its head and the bytes
/// before its offset is read from the checkpoint's byte offset only: the lines it gained since. A checkpoint
/// records the roles it was archived with; when `roles` differ, a changed file is read in full, so
/// the rows of a role the pass newly keeps are written. A checkpoint also records the `ROLE_REVISION`
/// its roles were written under; one under an older revision is read in full. A file that vanishes
/// before it is read is a warning, and its checkpoint is left as it was. A file that gets a lane row
/// (`gets_lane_row`) is left not current (`PASS_PENDING_MTIME_MS`) and noted in `pending`, for
/// `archive_lanes` to release.
fn archive_file(
    conn: &Connection,
    candidate: &Candidate,
    header: &SessionHeader,
    roles: &[String],
    now_ms: i64,
    pending: &mut Pending,
    report: &mut Report,
) -> anyhow::Result<()> {
    let (source, root, path) = (
        candidate.source.as_str(),
        candidate.root.as_path(),
        candidate.path.as_path(),
    );
    // A lane's tool rows are written from its lane record; any other transcript's are written as root rows.
    let is_root = !header.is_lane();
    // A lane's rows carry its lane and seat, so a reader that means the root's own messages can tell
    // another agent's text apart; a root transcript passes neither.
    let (lane, seat) = if is_root {
        (None, None)
    } else {
        (
            header.lane.as_deref(),
            header
                .child_composition
                .as_ref()
                .and_then(|composition| composition.seat.as_deref()),
        )
    };
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) => {
            report.warnings.push(format!("{}: {error}", path.display()));
            report.skipped.unreadable.note(path);
            return Ok(());
        }
    };
    let mtime_ms = modified_ms(&meta);
    let size = i64::try_from(meta.len())?;
    let key = candidate.key.as_path();
    if is_checkpointed(conn, key, mtime_ms, size)? {
        report.files_current += 1;
        return Ok(());
    }
    let marked = gets_lane_row(header, source, root, path);
    let stored_mtime_ms = if marked { PASS_PENDING_MTIME_MS } else { mtime_ms };
    let file = key.to_string_lossy().into_owned();
    let roles_now = roles_key(roles);
    // A checkpoint written under other roles has not seen the rows these roles keep: read in full.
    if let Some(checkpoint) =
        read_checkpoint(conn, &file)?.filter(|checkpoint| checkpoint.roles == roles_now)
    {
        // One open serves the parse and the hashes, so both describe the same bytes.
        let read = open_transcript(path).and_then(|(mut handle, decoded_len)| {
            let appended = appended_entries_shared(&mut *handle, path, &checkpoint, decoded_len)?;
            Ok((handle, appended))
        });
        // A file that cannot be opened, decompressed or parsed costs only itself: its rows and
        // checkpoint stay, and the pass goes on to the other files.
        let (mut handle, appended) = match read {
            Ok(read) => read,
            Err(error) => {
                report
                    .warnings
                    .push(format!("{}: {error:#}", path.display()));
                if error.downcast_ref::<std::io::Error>().is_some() {
                    report.skipped.unreadable.note(path);
                } else {
                    report.skipped.rejected.note(path);
                }
                return Ok(());
            }
        };
        // A result whose call sits before the checkpoint has no command in this batch, so the file is
        // read in full and its row takes the command.
        // A typed user message whose pre-reply entry sits before the checkpoint is read in full, so its line is taken out.
        let appended = appended.filter(|(appended, _)| {
            !(is_root && answers_unseen_call(&appended.entries)) && !rows::leaves_batch(&appended.entries)
        });
        if let Some((appended, reused)) = appended {
            // The file moved while this handle read it: the checkpoint would describe other bytes,
            // so it is not written and the next pass reads the file again.
            let after = fs::metadata(path)?;
            if modified_ms(&after) != mtime_ms || i64::try_from(after.len())? != size {
                report.warnings.push(format!(
                    "{}: changed while it was read; the next pass reads it again",
                    path.display()
                ));
                report.skipped.changed_while_read.note(path);
                return Ok(());
            }
            let seq = checkpoint.seq + i64::try_from(appended.entries.len())?;
            let parsed_bytes = checkpoint.parsed_bytes + i64::try_from(appended.consumed)?;
            let (head_hash, tail_hash) =
                position_hashes(&mut handle, u64::try_from(parsed_bytes)?)?;
            let name = match renamed(&appended.entries) {
                Some(Some(name)) => name,
                Some(None) => stem_name(key),
                None => checkpoint.name,
            };
            let child = header.child_composition.is_some();
            let (new_rows, carried) = rows::rows_after_turn(
                &checkpoint.session_id,
                &appended.entries,
                usize::try_from(checkpoint.seq)?,
                child,
                &checkpoint.turn,
            )?;
            let tools = if is_root {
                tool_call_rows(&appended.entries, usize::try_from(checkpoint.seq)?)?
            } else {
                Vec::new()
            };
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            if overtaken(&tx, &file, path, parsed_bytes, &roles_now)? {
                return Ok(());
            }
            reconcile_appended_owner(&tx, &file, lane, seat)?;
            cold::carry_seal(&tx, &checkpoint.session_id, &file)?;
            insert_rows(
                &tx,
                &new_rows,
                roles,
                &file,
                &checkpoint.workspace,
                source,
                report,
                lane,
                seat,
            )?;
            report.messages_added += write_tool_rows(
                &tx,
                &file,
                &checkpoint.workspace,
                source,
                None,
                None,
                &tools,
            )?;
            count_checkpointed(&tx, &file, path, report)?;
            tx.execute(
                // A root keeps its tool_indexed: a pre-existing root still pending is parsed whole by the
                // backfill. A lane's rows are the lane walk's, so its append marks it indexed. An indexed
                // file has just had its owners reconciled.
                "UPDATE archived_file SET name = ?2, mtime_ms = ?3, size = ?4, seq = ?5, \
                 parsed_bytes = ?6, archived_at_ms = ?7, source = ?8, head_hash = ?9, \
                 tail_hash = ?10, roles = ?11, turn = ?14, \
                 tool_indexed = CASE WHEN ?12 OR tool_indexed != 0 THEN ?13 ELSE 0 END WHERE path = ?1",
                params![
                    &file,
                    &name,
                    stored_mtime_ms,
                    size,
                    seq,
                    parsed_bytes,
                    now_ms,
                    source,
                    head_hash,
                    tail_hash,
                    roles_now,
                    !is_root,
                    OWNERS_RECONCILED,
                    carried,
                ],
            )?;
            tx.commit()?;
            if marked {
                pending.insert(file, (mtime_ms, size, parsed_bytes));
            }
            // `files` counts whole-file opens; an append reads only its bytes, and none when the memo answered.
            if !reused {
                report.parsed.bytes += appended.consumed;
            }
            return Ok(());
        }
    }
    let manager = match SessionManager::open_read_only_lenient(path) {
        Ok(manager) => manager,
        Err(error) => {
            report
                .warnings
                .push(format!("{}: {error:#}", path.display()));
            report.skipped.rejected.note(path);
            return Ok(());
        }
    };
    // The offsets the next pass resumes from: nothing when the file moved while it was read. A file
    // that vanished since it was opened is skipped with its checkpoint untouched.
    let (parsed_bytes, head_hash, tail_hash) = match checkpoint_position(path, mtime_ms, size) {
        Ok(position) => position.unwrap_or((0, String::new(), String::new())),
        Err(error) if vanished(&error) => {
            report
                .warnings
                .push(format!("{}: {error:#}", path.display()));
            report.skipped.unreadable.note(path);
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    report.parsed.record(meta.len());
    let workspace = workspace(root, path);
    let entries = manager.entries()?;
    let (rows, carried) = rows::rows_after_turn(
        &manager.header().id,
        &entries,
        0,
        manager.header().child_composition.is_some(),
        "unknown",
    )?;
    let tools = if is_root {
        tool_call_rows(&entries, 0)?
    } else {
        Vec::new()
    };
    // The entry count is the slot count, read from the heads: `entries()` would build a Vec over
    // every entry, and bodies that are not resident would be read from disk, while the lock is held.
    let seq = i64::try_from(manager.entry_count())?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if overtaken(&tx, &file, path, parsed_bytes, &roles_now)? {
        return Ok(());
    }
    drop_rows_not_in(&tx, &file, &rows, now_ms)?;
    cold::carry_seal(&tx, &manager.header().id, &file)?;
    insert_rows(&tx, &rows, roles, &file, &workspace, source, report, lane, seat)?;
    set_row_owner(&tx, &file, lane, seat)?;
    report.messages_added += write_tool_rows(&tx, &file, &workspace, source, None, None, &tools)?;
    count_checkpointed(&tx, &file, path, report)?;
    let name = manager.session_name().unwrap_or_else(|| stem_name(key));
    tx.execute(
        "INSERT INTO archived_file \
         (path, workspace, session_id, name, mtime_ms, size, seq, archived_at_ms, source, \
         parsed_bytes, head_hash, tail_hash, roles, role_revision, tool_indexed, lane, turn) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17) \
         ON CONFLICT(path) DO UPDATE SET workspace = excluded.workspace, \
         session_id = excluded.session_id, name = excluded.name, mtime_ms = excluded.mtime_ms, \
         size = excluded.size, seq = excluded.seq, archived_at_ms = excluded.archived_at_ms, \
         source = excluded.source, parsed_bytes = excluded.parsed_bytes, \
         head_hash = excluded.head_hash, tail_hash = excluded.tail_hash, roles = excluded.roles, \
         role_revision = excluded.role_revision, tool_indexed = excluded.tool_indexed, lane = excluded.lane, \
         turn = excluded.turn",
        params![
            &file,
            &workspace,
            &manager.header().id,
            &name,
            stored_mtime_ms,
            size,
            seq,
            now_ms,
            source,
            parsed_bytes,
            head_hash,
            tail_hash,
            roles_now,
            ROLE_REVISION,
            OWNERS_RECONCILED,
            header.is_lane(),
            carried,
        ],
    )?;
    tx.commit()?;
    if marked {
        pending.insert(file, (mtime_ms, size, parsed_bytes));
    }
    Ok(())
}

/// Whether the file's checkpoint already stands past the bytes this write read, in the file as it
/// is now: the sessions writer pushed later entries while they were being parsed. Writing would
/// move the checkpoint back and, on a full read, drop their rows, and everything up to it is already
/// written. Read under the write lock, so no push lands between this and the write.
fn overtaken(
    tx: &Transaction<'_>,
    file: &str,
    path: &Path,
    parsed_bytes: i64,
    roles_now: &str,
) -> anyhow::Result<bool> {
    let held: Option<i64> = tx
        .query_row(
            "SELECT parsed_bytes FROM archived_file WHERE path = ?1 AND roles = ?2 AND role_revision >= ?3",
            params![file, roles_now, ROLE_REVISION],
            |row| row.get(0),
        )
        .optional()?;
    let Some(held) = held.filter(|held| *held > parsed_bytes) else {
        return Ok(false);
    };
    // A checkpoint past the end belongs to a file since rewritten shorter: this write replaces it.
    Ok(u64::try_from(held)? <= fs::metadata(path)?.len())
}

/// The roles a checkpoint records: the roles sorted and joined by `,`.
fn roles_key(roles: &[String]) -> String {
    let mut sorted: Vec<&str> = roles.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.join(",")
}

/// Counts a file whose checkpoint this run writes: `updated` when the archive holds a message row for
/// it, else `no_archivable_role`. The checkpoint is written either way, so the file is not read again.
fn count_checkpointed(
    tx: &Transaction<'_>,
    file: &str,
    path: &Path,
    report: &mut Report,
) -> rusqlite::Result<()> {
    let held: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM session_messages WHERE session_file = ?1)",
        params![file],
        |row| row.get(0),
    )?;
    if held {
        report.files_updated += 1;
    } else {
        report.skipped.no_archivable_role.note(path);
    }
    Ok(())
}

/// Whether `error` is a file that is not there to open or stat.
fn vanished(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Writes the rows whose role is in `roles`, each on `(session_file, entry_id)`: a row the archive holds
/// unchecked takes the walk's provenance and text once a later read settles it. Counts the rows written.
#[allow(clippy::too_many_arguments)]
fn insert_rows(
    tx: &Transaction<'_>,
    found: &[rows::Row],
    roles: &[String],
    file: &str,
    workspace: &str,
    source: &str,
    report: &mut Report,
    lane: Option<&str>,
    seat: Option<&str>,
) -> anyhow::Result<()> {
    let floor = tool_prune::stored_floor(tx)?;
    for row in found {
        // A row the archive holds for this entry takes the role the writer gives it: a custom message
        // held as user is relabelled, never dropped.
        tx.execute(
            "UPDATE session_messages SET role = ?1 \
             WHERE session_file = ?2 AND entry_id = ?3 AND role != ?1",
            params![row.role.as_ref(), file, &row.entry_id],
        )?;
        if !roles.iter().any(|role| role.as_str() == row.role.as_ref()) {
            continue;
        }
        // A `tool` row older than the last prune's cutoff is one the prune deleted: it is not written again.
        if row.role.as_ref() == "tool" && row.ts_ms < floor {
            continue;
        }
        report.messages_added += tx.execute(
            "INSERT INTO session_messages \
             (workspace, session_file, seq, timestamp_ms, role, text, model, source, entry_id, provenance, pre_reply_checked, lane, seat) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
             ON CONFLICT(session_file, entry_id) DO UPDATE SET text = excluded.text, \
             provenance = excluded.provenance, pre_reply_checked = excluded.pre_reply_checked \
             WHERE (session_messages.pre_reply_checked = 0 AND excluded.pre_reply_checked = 1) \
                OR session_messages.provenance IS NOT excluded.provenance",
            params![
                workspace,
                file,
                i64::try_from(row.seq)?,
                row.ts_ms,
                row.role,
                &row.text,
                &row.model,
                source,
                &row.entry_id,
                &row.provenance,
                row.pre_reply_checked,
                lane,
                seat,
            ],
        )?;
    }
    Ok(())
}

/// Gives every message row of the file at `file` the lane and seat its transcript runs under, so a
/// reader that means the root's own messages can tell another agent's text apart. A root transcript
/// passes neither, which also clears a value an older pass wrote. New rows carry the owner from their
/// insert, so only a row whose owner differs is rewritten. This reads every row of the file, so an
/// append goes through `reconcile_appended_owner`.
fn set_row_owner(
    tx: &Transaction<'_>,
    file: &str,
    lane: Option<&str>,
    seat: Option<&str>,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE session_messages SET lane = ?2, seat = ?3 \
         WHERE session_file = ?1 AND (lane IS NOT ?2 OR seat IS NOT ?3)",
        params![file, lane, seat],
    )?;
    Ok(())
}

/// `set_row_owner` for an append, which runs it only when owners may differ: the file is not marked
/// `OWNERS_RECONCILED`, or one non-`tool:` row (they all share one owner) has another owner.
fn reconcile_appended_owner(
    tx: &Transaction<'_>,
    file: &str,
    lane: Option<&str>,
    seat: Option<&str>,
) -> rusqlite::Result<()> {
    let differs: bool = tx.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM archived_file WHERE path = ?1 AND tool_indexed = ?4) \
         OR EXISTS (SELECT 1 FROM (SELECT lane, seat FROM session_messages \
         WHERE session_file = ?1 AND entry_id NOT LIKE 'tool:%' LIMIT 1) \
         WHERE lane IS NOT ?2 OR seat IS NOT ?3)",
        params![file, lane, seat, OWNERS_RECONCILED],
        |row| row.get(0),
    )?;
    if differs {
        set_row_owner(tx, file, lane, seat)?;
    }
    Ok(())
}

/// Writes the tool rows of one lane run and marks it indexed. They carry the run's owner, which can
/// differ from the transcript header's, so a file they changed loses `OWNERS_RECONCILED`.
fn write_lane_run_rows(tx: &Transaction<'_>, run: &LaneRun) -> anyhow::Result<usize> {
    let added = insert_tool_rows(tx, run)?;
    if added > 0 {
        tx.execute(
            "UPDATE archived_file SET tool_indexed = 1 WHERE path = ?1 AND tool_indexed = ?2",
            params![&run.transcript, OWNERS_RECONCILED],
        )?;
    }
    mark_tool_indexed(tx, &run.transcript)?;
    Ok(added)
}

/// Copies the metrics `call` rows the archive does not hold. The metrics database is attached only
/// for this copy, after every file transaction has committed. A metrics index that cannot be
/// attached or read is a source warning and copies nothing. A failed write to `usage_events` is a
/// destination failure: `usage_write` names it, and a lock or a constraint is also a lost row.
/// The database is detached on every path after the attach.
fn archive_usage(conn: &Connection, metrics_db: &Path, report: &mut Report) {
    let from = metrics_db.display();
    if conn
        .execute(
            "ATTACH DATABASE ?1 AS metrics",
            params![metrics_db.to_string_lossy()],
        )
        .is_err()
    {
        report.warnings.push(format!(
            "usage rows from {from}: the metrics index could not be attached"
        ));
        return;
    }
    if conn
        .query_row("SELECT COUNT(*) FROM metrics.call", [], |row| {
            row.get::<_, i64>(0)
        })
        .is_err()
    {
        report.warnings.push(format!(
            "usage rows from {from}: the metrics index could not be read"
        ));
    } else {
        let dropped = usage_write(
            report,
            &from,
            "usage_events copy drop",
            staged_write(conn, USAGE_COPY_DROP),
        );
        let inserted = usage_write(
            report,
            &from,
            "usage_events insert",
            staged_write(conn, USAGE_INSERT),
        );
        let backfilled = usage_write(
            report,
            &from,
            "usage_events backfill",
            staged_write(conn, USAGE_BACKFILL),
        );
        let turns = usage_write(
            report,
            &from,
            "usage_events turn backfill",
            staged_write(conn, USAGE_TURN_BACKFILL),
        );
        if let (Some(_), Some(added), Some(_), Some(_)) = (dropped, inserted, backfilled, turns) {
            report.usage_added = added;
        }
    }
    if conn.execute("DETACH DATABASE metrics", []).is_err() {
        report.warnings.push(format!(
            "usage rows from {from}: the metrics index could not be detached"
        ));
    }
}

/// Stages one `usage_events` write in `temp.usage_stage`, applies it and drops the table, also when a
/// step failed. The two statements autocommit apart, so the archive's write lock covers only the apply.
/// Returns the rows the apply changed.
fn staged_write(conn: &Connection, (stage, apply): (&str, &str)) -> rusqlite::Result<usize> {
    let changed = conn
        .execute(stage, [])
        .and_then(|_| conn.execute(apply, []));
    let dropped = conn.execute("DROP TABLE IF EXISTS temp.usage_stage", []);
    changed.and_then(|changed| dropped.map(|_| changed))
}

/// Notes one failed `usage_events` write of the metrics copy: the warning names the write and the
/// metrics index, and a lock or a constraint is also a lost row under that name. Returns the rows
/// the write changed, or `None` when it failed.
fn usage_write(
    report: &mut Report,
    from: &dyn std::fmt::Display,
    write: &str,
    result: rusqlite::Result<usize>,
) -> Option<usize> {
    match result {
        Ok(changed) => Some(changed),
        Err(error) => {
            let named = format!("{write} from {from}");
            report.warnings.push(format!("{named}: {error}"));
            if let Some(cause) = LostCause::of_error(&anyhow::Error::from(error)) {
                push_lost(&mut report.lost, named, cause);
            }
            None
        }
    }
}

/// The project folder the knowledge base keeps its docs pages in, as `frank kb` reads it.
const KB_DOCS_DIR: &str = "docs";

/// Stores every `*.md` file under `root` in `doc`. A file whose modification time and size match
/// its row is skipped without being read; a changed one is rewritten in place and its FTS rows with
/// it. A root that is not a directory holds nothing. Rows are never deleted, so a document removed
/// from the vault stays searchable.
///
/// `claimed` is given by an owning pass (the `docRoots` roots): its folder name is the
/// row's `source`, and it rewrites a row whose `source` differs. The set holds the paths the owning
/// passes of one run already stored, so a file under two owning roots takes the label of the first
/// root, in config order, and is not rewritten by the second. A pass with no claims (the knowledge
/// base's `docs/` and `kb.dir` folders, non-owning by contract) keeps the `source` of every row it finds.
fn archive_docs(
    conn: &Connection,
    root: &Path,
    claimed: Option<&mut HashSet<String>>,
    now_ms: i64,
    report: &mut Report,
) -> anyhow::Result<()> {
    if !root.is_dir() {
        return Ok(());
    }
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let source = source_name(&root);
    let mut files = Vec::new();
    walk_docs(&root, &mut files, &mut report.warnings);
    files.sort();
    store_docs(conn, files, claimed, &source, now_ms, report)
}

/// Stores each of `files` in `doc` under `source`, as `archive_docs` describes.
fn store_docs(
    conn: &Connection,
    files: Vec<PathBuf>,
    claimed: Option<&mut HashSet<String>>,
    source: &str,
    now_ms: i64,
    report: &mut Report,
) -> anyhow::Result<()> {
    let owns_source = claimed.is_some();
    report.docs_seen += files.len();
    let mut taken = Vec::new();
    let mut writes = Vec::new();
    let mut unchanged_query = if files.is_empty() {
        None
    } else {
        Some(conn.prepare(
            "SELECT mtime_ms = ?2 AND size = ?3 AND (?4 = 0 OR source = ?5) \
             FROM doc WHERE path = ?1",
        )?)
    };
    for path in files {
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                report.warnings.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let (mtime_ms, size) = (modified_ms(&meta), i64::try_from(meta.len())?);
        let key = path.to_string_lossy();
        if claimed.as_deref().is_some_and(|set| set.contains(&*key)) {
            continue;
        }
        let owns = i64::from(owns_source);
        let unchanged = match unchanged_query.as_mut() {
            Some(query) => query
                .query_row(params![key, mtime_ms, size, owns, source], |row| {
                    row.get::<_, bool>(0)
                })
                .optional()?,
            None => None,
        };
        if unchanged == Some(true) {
            taken.push(key.to_string());
            continue;
        }
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                report.warnings.push(format!("{}: {error}", path.display()));
                continue;
            }
        };
        let title = doc_title(&text, &path);
        writes.push((key.to_string(), title, mtime_ms, size, text, owns));
        report.docs_updated += 1;
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for (key, title, mtime_ms, size, text, owns) in &writes {
        tx.execute(
            "INSERT INTO doc (path, source, title, mtime_ms, size, text, archived_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(path) DO UPDATE SET \
             source = CASE WHEN ?8 = 1 THEN excluded.source ELSE doc.source END, \
             title = excluded.title, mtime_ms = excluded.mtime_ms, size = excluded.size, \
             text = excluded.text, archived_at_ms = excluded.archived_at_ms",
            params![key, source, title, mtime_ms, size, text, now_ms, owns],
        )?;
        taken.push(key.clone());
    }
    tx.commit()?;
    // Claimed only once the rows are committed: a rolled-back root leaves no claim for the next.
    if let Some(set) = claimed {
        set.extend(taken);
    }
    Ok(())
}

/// A `doc` row's `source`: the name of the folder its file was indexed under.
fn source_name(root: &Path) -> String {
    root.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What `frank kb add` indexes: the markdown files under `docs`, then the one `note` it wrote in
/// `note_dir`, as `archive` stores them. The rest of `note_dir` is left to the archive passes: a
/// shared vault holds tens of thousands of files. It does not own the `source` of a row it finds, so
/// a document `docRoots` labels keeps that label. The new and changed documents get their tags. The
/// report's warnings are the files it could not read.
pub fn archive_kb_note(
    conn: &Connection,
    docs: &Path,
    note_dir: &Path,
    note: &Path,
    now_ms: i64,
) -> anyhow::Result<Report> {
    let mut report = Report::default();
    archive_docs(conn, docs, None, now_ms, &mut report)?;
    // Canonical, as the walk of a canonical root spells them.
    let note = fs::canonicalize(note)?;
    let note_dir = fs::canonicalize(note_dir)?;
    // A note under `docs` was stored by the walk above and keeps its label.
    store_docs(
        conn,
        vec![note],
        None,
        &source_name(&note_dir),
        now_ms,
        &mut report,
    )?;
    doc_tags::refresh(conn)?;
    Ok(report)
}

/// Collects the `*.md` files under `dir`, at any depth, without following symlinks or entering
/// dot-directories (`.git`, `.obsidian`).
fn walk_docs(dir: &Path, files: &mut Vec<PathBuf>, warnings: &mut Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            warnings.push(format!("{}: {error}", dir.display()));
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let hidden = entry.file_name().to_string_lossy().starts_with('.');
        if kind.is_dir() && !hidden {
            walk_docs(&path, files, warnings);
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "md") {
            files.push(path);
        }
    }
}

/// The first `# ` heading of a markdown file, else the file's name without its extension.
fn doc_title(text: &str, path: &Path) -> String {
    text.lines()
        .find_map(|line| line.strip_prefix("# "))
        .map(|heading| heading.trim().to_owned())
        .filter(|heading| !heading.is_empty())
        .or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

/// Diffs `build` against the build log's rows (`builds.tsv`, read by `metrics::program::read_builds`),
/// so the table follows the file, rows removed from it included; a repeated hold keeps its last row
/// in file order. Only new or changed rows are written and rows absent from the file are deleted:
/// the final contents are the desired PK map either way. Returns the rebuild count (`builds.len()`).
fn archive_builds(
    conn: &Connection,
    builds: &[program_import::BuildRecord],
) -> anyhow::Result<usize> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    {
        let mut existing = tx.prepare_cached(
            "SELECT unit, profile, ts, seconds, bytes, branch, exit, wait_seconds, machine FROM build",
        )?;
        let mut current: BTreeMap<(String, String, String), (Option<f64>, Option<i64>, Option<String>, Option<i64>, Option<f64>, Option<String>)> = BTreeMap::new();
        let mut rows = existing.query([])?;
        while let Some(row) = rows.next()? {
            current.insert(
                (row.get(0)?, row.get(1)?, row.get(2)?),
                (
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ),
            );
        }
        drop(rows);
        drop(existing);
        let desired: BTreeMap<(&str, &str, &str), &program_import::BuildRecord> = builds
            .iter()
            .map(|build| ((build.unit.as_str(), build.profile.as_str(), build.ts.as_str()), build))
            .collect();
        let mut delete = tx.prepare_cached("DELETE FROM build WHERE unit = ?1 AND profile = ?2 AND ts = ?3")?;
        for key in current.keys() {
            if !desired.contains_key(&(key.0.as_str(), key.1.as_str(), key.2.as_str())) {
                delete.execute(params![key.0, key.1, key.2])?;
            }
        }
        drop(delete);
        let mut insert = tx.prepare_cached(
            "INSERT OR REPLACE INTO build (unit, profile, ts, seconds, bytes, branch, exit, wait_seconds,
             machine) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        for build in builds {
            let unchanged = current
                .get(&(build.unit.clone(), build.profile.clone(), build.ts.clone()))
                .is_some_and(|stored| *stored == (build.seconds, build.bytes, build.branch.clone(), build.exit, build.wait_seconds, build.machine.clone()));
            if unchanged {
                continue;
            }
            insert.execute(params![
                build.unit,
                build.profile,
                build.ts,
                build.seconds,
                build.bytes,
                build.branch,
                build.exit,
                build.wait_seconds,
                build.machine
            ])?;
        }
    }
    tx.commit()?;
    Ok(builds.len())
}

/// The observed mtime, size and `parsed_bytes` of each file a pass left marked, by path.
type Pending = HashMap<String, (i64, i64, i64)>;

/// Whether `archive_lanes` builds a row from this transcript: a lane, or one of Frank's own nested
/// transcripts under a parent transcript that names a parent session.
fn gets_lane_row(header: &SessionHeader, source: &str, root: &Path, path: &Path) -> bool {
    header.is_lane()
        || (source == FRANK_SOURCE && header.parent_session.is_some() && parent_transcript(root, path).is_some())
}

/// Commits, then sleeps as long as the write lock was held: SQLite's busy handler polls, so back to back
/// transactions would leave a waiting writer no gap it can hit.
fn commit_then_leave_gap(tx: Transaction<'_>, locked: Instant) -> rusqlite::Result<()> {
    tx.commit()?;
    std::thread::sleep(locked.elapsed());
    Ok(())
}

/// Builds and upserts the `lane_runs` row of every lane transcript in `best`. A transcript that is
/// not a lane (no child composition and no lane in its header) is passed over, unless it is one of
/// Frank's own nested transcripts under a parent transcript that names a parent session: it gets its
/// row too, with `parent` set to that session, which is the child link. `lane_runs` is Frank's lane
/// record, so a foreign root's nested transcripts get no row; they keep their `archived_file` row.
/// Each stub record, run and backfill run commits in its own immediate transaction, so the write lock
/// is not held across lanes. The transaction that writes a run's row releases its file's `pending` mark,
/// so a pass that stops part way leaves the files it did not commit marked for the next pass.
#[allow(clippy::too_many_arguments)]
fn archive_lanes(
    conn: &Connection,
    best: &BTreeMap<String, (SessionHeader, Candidate)>,
    lanes: &[LaneRecord],
    reviewer_seat: &str,
    wait_log: Option<&Path>,
    now_ms: i64,
    playbook_of: fn(&str) -> Option<String>,
    backfill_bytes: u64,
    report_page_bytes: usize,
    pending: &Pending,
    report: &mut Report,
) -> anyhow::Result<()> {
    let reviewer_seat = reviewer_seat.to_owned();
    let records: Vec<(Option<PathBuf>, Option<&OsStr>, &LaneRecord)> = lanes.iter().filter_map(|record| {
        let transcript = Path::new(record.transcript.as_deref()?);
        Some((fs::canonicalize(transcript).ok(), transcript.file_name().map(plain_name), record))
    }).collect();
    // Last index per key, the record a reverse scan finds first; unresolved records match by name. Paths and
    // names are the plain ones, so a record matches its transcript with or without `.zst`.
    let (mut by_canonical, mut unresolved_by_name, mut by_name) = (HashMap::new(), HashMap::new(), HashMap::new());
    for (index, (resolved, file, _)) in records.iter().enumerate() {
        by_name.insert(*file, index);
        match (resolved, file) {
            (Some(path), _) => { by_canonical.insert(plain_path(path), index); }
            (None, Some(name)) => { unresolved_by_name.insert(*name, index); }
            (None, None) => {}
        }
    }
    // The record that names a stored transcript: an exact path match outranks a file-name match.
    let record_for = |transcript: &str| {
        let path = Path::new(transcript);
        by_canonical.get(path).or_else(|| by_name.get(&path.file_name())).map(|&index| records[index].2)
    };
    let mut ledgers: HashMap<PathBuf, Vec<ChildEntry>> = HashMap::new();
    // Every parse happens before a write lock is taken; each lane's rows are written in their own transaction.
    let mut runs: Vec<LaneRun> = Vec::new();
    for (header, candidate) in best.values() {
        let path = candidate.path.as_path();
        if !gets_lane_row(header, &candidate.source, &candidate.root, path) { continue; }
        report.lanes_seen += 1;
        let manager = match SessionManager::open_read_only_lenient(path) {
            Ok(manager) => manager,
            Err(error) => { report.warnings.push(format!("{}: {error:#}", path.display())); continue; }
        };
        let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        report.parsed.record(bytes);
        let plain = plain_path(path);
        let (Some(dir), Some(name)) = (path.parent(), plain.file_name()) else { continue; };
        let siblings = ledgers.entry(dir.to_path_buf()).or_insert_with(|| read(dir));
        let ledger = siblings.iter().find(|child| child.transcript.as_deref().and_then(Path::file_name) == Some(name));
        let canonical = fs::canonicalize(path).ok().map(|ours| plain_path(&ours));
        // A revived lane keeps its transcript and gets a newer record, so the last record that
        // names the path is the lane's own state, not the earlier one it resumed.
        let record = match &canonical {
            Some(ours) => by_canonical.get(ours.as_path()).copied().max(unresolved_by_name.get(&name).copied()),
            None => by_name.get(&Some(name)).copied(),
        }.map(|index| records[index].2);
        let children = read(&child_dir(path));
        let mut run = lane_run(&LaneInput {
            playbook_of,
            path,
            source: &candidate.source,
            workspace: workspace(&candidate.root, path),
            manager: &manager,
            record,
            ledger,
            children: &children,
            reviewer_seat: &reviewer_seat,
            wait_log,
        })?;
        // Tool rows and the pending mark are keyed as the file's message rows are.
        run.transcript = candidate.key.to_string_lossy().into_owned();
        if record.is_none() { keep_stored_identity(conn, &mut run)?; }
        report.lanes_written += 1;
        runs.push(run);
    }
    rebuild_lost_rows(conn, &records, &by_name, &mut runs, &mut ledgers, &reviewer_seat, wait_log, playbook_of, backfill_bytes, report_page_bytes, report)?;
    lane_orphans::lanes_outside_the_walk(conn, &records, record_for, &mut runs, &mut ledgers, &reviewer_seat, wait_log, playbook_of, report)?;
    // A finished lane's file never changes, so the walk above never opens it again. A database
    // written before tool rows existed, or a pass that stored the lane before its record arrived,
    // still has to answer which lane ran which command. Parse each checkpointed transcript that
    // has no tool row once; later passes see the rows and skip it.
    let mut backfill = Vec::new();
    let missing = transcripts_without_tool_rows(conn)?;
    let run_transcripts: HashSet<&str> = runs.iter().map(|run| run.transcript.as_str()).collect();
    let run_names: HashSet<Option<&OsStr>> = runs.iter().map(|run| Path::new(&run.transcript).file_name()).collect();
    for (transcript, source, workspace) in &missing {
        let path = PathBuf::from(transcript);
        let name = path.file_name();
        if run_transcripts.contains(transcript.as_str()) || run_names.contains(&name) { continue; }
        let manager = match SessionManager::open_read_only_lenient(&path) {
            Ok(manager) => manager,
            Err(error) => { report.warnings.push(format!("{}: {error:#}", path.display())); continue; }
        };
        let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        report.parsed.record(bytes);
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let siblings = ledgers.entry(dir.clone()).or_insert_with(|| read(&dir));
        let ledger = siblings.iter().find(|child| child.transcript.as_deref().and_then(Path::file_name) == name);
        let record = record_for(transcript.strip_suffix(".zst").unwrap_or(transcript));
        let children = read(&child_dir(&path));
        let mut run = lane_run(&LaneInput {
            playbook_of,
            path: &path,
            source,
            workspace: workspace.clone(),
            manager: &manager,
            record,
            ledger,
            children: &children,
            reviewer_seat: &reviewer_seat,
            wait_log,
        })?;
        // The stored row is the identity a later record already published. Do not upsert: a
        // backfill with no lane record would blank label, branch and profile that lanes.tsv
        // has already dropped.
        if let Some((lane, seat)) = stored_lane(conn, transcript)? {
            run.lane = lane;
            run.seat = seat.or(run.seat);
        }
        backfill.push(run);
    }
    let successors = transcript_successors(lanes);
    for run in &mut runs {
        if let Some(p) = run.parent.as_deref() {
            let r = newest_in_chain(&successors, p);
            if r != p { run.parent = Some(r.to_owned()); }
        }
    }
    let seen: HashSet<&str> = runs.iter().map(|r| r.lane.as_str()).collect();
    for rec in lanes {
        let succ = successors.contains_key(rec.id.as_str());
        if succ && matches!(rec.state.as_deref(), Some(s) if LaneState::from_word(s).is_settled()) {
            // A revived original whose transcript a successor now holds: its own record has
            // settled, but the skip below left its stub row running. Close only that stub row
            // (stored running, no transcript of its own) with the same narrow update as the
            // stored-row close below; the successor's row is never touched. A running record,
            // a non-running stored row, or a stored transcript the walk owns each leave it be.
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let locked = Instant::now();
            let stored: Option<(Option<String>, String)> = tx
                .query_row(
                    "SELECT state, transcript FROM lane_runs WHERE lane = ?1",
                    params![rec.id],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .ok()
                .flatten();
            if let Some((Some(_state), _transcript)) = stored.filter(|(s, t)| s.as_deref() == Some("running") && t.is_empty()) {
                let stub = lane_run::lane_run_from_record(rec, rec.parent.clone());
                tx.execute(
                    "UPDATE lane_runs SET state = ?1, updated_at_ms = ?2, error = ?3 WHERE lane = ?4",
                    params![stub.state, now_ms, stub.error, rec.id],
                )?;
            }
            commit_then_leave_gap(tx, locked)?;
        }
        if succ { continue; }
        let Some(p) = rec.parent.as_deref() else { continue; };
        if seen.contains(rec.id.as_str()) { continue; }
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        let stored_state: Option<Option<String>> = tx
            .query_row(
                "SELECT state FROM lane_runs WHERE lane = ?1",
                params![rec.id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten();
        if stored_state.is_some() {
            // A stored row first takes the stub's guarded outcome refresh (stale, transcript-less
            // rows only), then a stored `running` the record has since settled closes by a narrow
            // state/error update, so a transcript a successor lane now holds is not duplicated.
            let stub = lane_run::lane_run_from_record(rec, Some(newest_in_chain(&successors, p).to_owned()));
            upsert_stub(&tx, &stub, now_ms)?;
            if stored_state == Some(Some("running".to_owned()))
                && matches!(stub.state.as_deref(), Some(s) if LaneState::from_word(s).is_settled())
            {
                tx.execute(
                    "UPDATE lane_runs SET state = ?1, updated_at_ms = ?2, error = ?3 WHERE lane = ?4",
                    params![stub.state, now_ms, stub.error, rec.id],
                )?;
            }
            commit_then_leave_gap(tx, locked)?;
            continue;
        }
        let stub = lane_run::lane_run_from_record(rec, Some(newest_in_chain(&successors, p).to_owned()));
        if upsert_stub(&tx, &stub, now_ms)? { report.lanes_added += 1; }
        commit_then_leave_gap(tx, locked)?;
    }
    for run in &runs {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        if upsert_lane(&tx, run, now_ms)? { report.lanes_added += 1; }
        report.messages_added += write_lane_run_rows(&tx, run)?;
        // Size and offset must still be the pass's own: a later push or `archive_one` that read more
        // moved one of them, so its mark stays.
        if let Some(&(mtime_ms, size, parsed_bytes)) = pending.get(&run.transcript) {
            tx.execute(
                "UPDATE archived_file SET mtime_ms = ?2 \
                 WHERE path = ?1 AND mtime_ms = ?3 AND size = ?4 AND parsed_bytes = ?5",
                params![&run.transcript, mtime_ms, PASS_PENDING_MTIME_MS, size, parsed_bytes],
            )?;
        }
        commit_then_leave_gap(tx, locked)?;
    }
    lane_orphans::close_stale_running(conn, &records, now_ms)?;
    for old_id in successors.keys() {
        let new_id = newest_in_chain(&successors, old_id);
        if new_id != old_id.as_str() {
            conn.execute("UPDATE lane_runs SET parent = ?1 WHERE parent = ?2", params![new_id, old_id])?;
        }
    }
    for run in &backfill {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        report.messages_added += write_lane_run_rows(&tx, run)?;
        commit_then_leave_gap(tx, locked)?;
    }
    Ok(())
}

/// A transcript file name without the `.zst` of its compressed form.
fn plain_name(name: &OsStr) -> &OsStr {
    name.to_str().and_then(|name| name.strip_suffix(".zst")).map_or(name, OsStr::new)
}

/// The folder beside the transcript at `path` that holds its child ledger: `X` for `X.jsonl` and for `X.jsonl.zst`.
fn child_dir(path: &Path) -> PathBuf {
    plain_path(path).with_extension("")
}

/// The plain path of the transcript a lane record names, resolved through whichever form is on disk.
fn record_key(transcript: &str) -> PathBuf {
    let plain = plain_path(Path::new(transcript));
    fs::canonicalize(&plain)
        .or_else(|_| fs::canonicalize(format!("{}.zst", plain.display())))
        .map_or(plain, |found| plain_path(&found))
}

/// The lane each lane transcript belongs to, keyed by the transcript's plain path, whether or not compression
/// renamed it: the last record that names it wins, as `archive_lanes` reads a revived lane's own state.
pub fn lanes_by_transcript(lanes: &[LaneRecord]) -> HashMap<PathBuf, String> {
    let mut by_path = HashMap::new();
    for record in lanes {
        let Some(transcript) = record.transcript.as_deref().filter(|t| !t.is_empty()) else {
            continue;
        };
        by_path.insert(record_key(transcript), record.id.clone());
    }
    by_path
}

/// `lanes_by_transcript` over the daemon's `lanes.tsv` records, for a caller holding none in memory.
pub fn lane_by_path(
    agent_dir: &Path,
    settings: &frank_settings::Settings,
) -> HashMap<PathBuf, String> {
    lanes_by_transcript(&lanes_tsv::lanes_tsv_records(agent_dir, settings))
}

/// `header` with its `lane` set to the lane whose record names `path`, for a lane transcript whose header
/// names no lane. `None` when the header already names one, or when it is not a lane, or when no record
/// names the file: the owner then stays unset, rather than a lane id made up from the file.
fn header_naming_lane(
    header: &SessionHeader,
    path: &Path,
    lane_by_path: &HashMap<PathBuf, String>,
) -> Option<SessionHeader> {
    if header.lane.is_some() || !header.is_lane() {
        return None;
    }
    let lane = lane_by_path.get(&plain_path(&fs::canonicalize(path).ok()?))?;
    let mut named = header.clone();
    named.lane = Some(lane.clone());
    Some(named)
}

fn transcript_successors(lanes: &[LaneRecord]) -> HashMap<String, String> {
    let (mut last, mut succ) = (HashMap::new(), HashMap::new());
    for r in lanes {
        let Some(t) = r.transcript.as_deref().filter(|t| !t.is_empty()) else { continue; };
        if let Some(prev) = last.insert(record_key(t), r.id.clone()) && prev != r.id { succ.insert(prev, r.id.clone()); }
    }
    succ
}

fn newest_in_chain<'a>(succ: &'a HashMap<String, String>, mut id: &'a str) -> &'a str {
    for _ in 0..succ.len() { match succ.get(id) { Some(n) => id = n.as_str(), None => break } }
    id
}

/// Sets the landing columns from the earliest receipt naming the lane's current READY. Direct
/// matches keep the receipt's landed sha (the squash); exact batch matches keep the full input
/// head, which is on trunk. Both use the receipt's order and time.
/// A receipt may fill a missing unit only if all direct matches agree on it; a car's name is not
/// its input's unit. The log's time is local with no zone; the `utc` modifier converts it.
const MARK_LANDED: &str = concat!("
DROP INDEX IF EXISTS landing_log_sha7;
DROP INDEX IF EXISTS landing_log_gated_sha7;
CREATE INDEX IF NOT EXISTS landing_log_sha_key ON landing_log (", sha_key!("sha"), ");
CREATE INDEX IF NOT EXISTS landing_log_gated_sha_key ON landing_log (", sha_key!("gated_sha"), ");
WITH receipts(lane, ts, unit, receipt_sha, landed_sha, unit_hint) AS (
  SELECT r.lane, l.ts, l.unit, l.sha, l.sha, l.unit FROM lane_runs r JOIN landing_log l
  ON ", same_commit!("l.sha", "r.ready_sha"), " OR ", same_commit!("l.gated_sha", "r.ready_sha"), "
  UNION ALL
  SELECT r.lane, b.ts, b.unit, b.sha, b.ready_sha, NULL FROM lane_runs r JOIN landing_batch_head b
  ON b.ready_sha = lower(r.ready_sha)
), ranked AS (
  SELECT lane, landed_sha, CAST(strftime('%s', ts, 'utc') AS INTEGER) * 1000 AS at_ms,
    CASE WHEN MIN(unit_hint) OVER by_lane = MAX(unit_hint) OVER by_lane
      THEN MIN(unit_hint) OVER by_lane END AS unit_hint,
    row_number() OVER (PARTITION BY lane ORDER BY ts, unit, receipt_sha) AS receipt_rank
  FROM receipts WINDOW by_lane AS (PARTITION BY lane)
)
UPDATE lane_runs SET landed = 1, unit = COALESCE(lane_runs.unit, ranked.unit_hint),
  landed_sha = ranked.landed_sha, landed_at_ms = ranked.at_ms
FROM ranked WHERE lane_runs.lane = ranked.lane AND ranked.receipt_rank = 1
AND (landed = 0 OR lane_runs.landed_sha IS NOT NULL)
AND (landed, lane_runs.unit, lane_runs.landed_sha, landed_at_ms) IS NOT
    (1, COALESCE(lane_runs.unit, ranked.unit_hint), ranked.landed_sha, ranked.at_ms)");

/// Sets a reviewer or verifier lane's `unit` to the unit of the writer whose READY sha is the head it judged.
/// The head is a reviewer's `review_runs.head_sha`, else the lane's newest `verdict.sha`. A writer is a lane of
/// any seat outside the non-writer seats (judges, leads and the read-only seats the `writers` query below
/// leaves out) with a `ready_sha` and no `report_routine`: a ROUTINE or SUPERSEDED report names another
/// lane's commit. A `docs-keeper` lane is a writer only for a head no other writer holds: it yields DOCS-OK, and
/// a commit it wrote itself is the only writer of its head. The unit is NULL when the head is unknown, no writer matches it (such as a later merge of
/// main) or writers of several units do, never the judge's own label. Every pass recomputes it, so a writer
/// archived after its judge and old rows are filled.
///
/// The two shas match by the `head_identity` rule. The matched writers must be one commit: every matched
/// `ready_sha` names the commit of the longest one (`top`), so the 7-char and 40-char forms of one commit agree while
/// two commits that share a short judged prefix give NULL.
const FILL_JUDGE_UNITS: &str = concat!(r"
WITH judged(lane, sha) AS MATERIALIZED (
  SELECT l.lane, LOWER(COALESCE(
    (SELECT r.head_sha FROM review_runs r WHERE r.run_key = l.lane),
    (SELECT NULLIF(v.sha, '') FROM verdict v WHERE v.lane = l.lane ORDER BY v.ts DESC, v.rowid DESC LIMIT 1)))
  FROM lane_runs l WHERE l.seat IN (?1, ?2)),
writers(prefix, sha, unit, keeper) AS MATERIALIZED (
  SELECT ", sha_key!("ready_sha"), r", LOWER(ready_sha), unit, COALESCE(seat, '') = 'docs-keeper' FROM lane_runs
  WHERE ready_sha IS NOT NULL AND report_routine = 0 AND COALESCE(seat, '') NOT IN (?1, ?2, 'lead', 'track-lead',
  'explorer', 'researcher', 'planner', 'evaluator', 'analyst', 'script-runner', 'diagnose')),
matched(lane, sha, unit, keeper) AS MATERIALIZED (
  SELECT j.lane, w.sha, w.unit, w.keeper
  FROM judged j JOIN writers w ON w.prefix = ", sha_key!("j.sha"), r"
    AND ", same_commit!("j.sha", "w.sha"), r"),
kept(lane, sha, unit, top) AS MATERIALIZED (
  SELECT m.lane, m.sha, m.unit, MAX(m.sha) OVER (PARTITION BY m.lane)
  FROM matched m
  WHERE m.keeper = 0 OR NOT EXISTS (SELECT 1 FROM matched x WHERE x.lane = m.lane AND x.keeper = 0)),
found(lane, unit) AS (
  SELECT j.lane, CASE WHEN COUNT(DISTINCT m.unit) = 1
    AND MIN(m.sha IS NULL OR ", same_commit!("m.top", "m.sha"), r") = 1 THEN MIN(m.unit) END
  FROM judged j LEFT JOIN kept m ON m.lane = j.lane
  GROUP BY j.lane)
UPDATE lane_runs SET unit = found.unit FROM found
WHERE lane_runs.lane = found.lane AND lane_runs.unit IS NOT found.unit
");

/// Fills `review_runs.parent_unit` from the spawning lane's unit. It runs after `MARK_LANDED`: a Frank unit's
/// unit is set when a `landing_log` row names it, after its reviewers were ingested. A Frank unit with neither a
/// `fix/` branch nor a `landing_log` row has no unit, so its reviewers stay NULL.
const FILL_PARENT_UNITS: &str = "UPDATE review_runs SET parent_unit = (SELECT p.unit FROM lane_runs l JOIN lane_runs p ON p.lane = l.parent WHERE l.lane = review_runs.lane) WHERE parent_unit IS NULL";

/// The outcome CASE (an earlier issue): the first class that matches wins, so a landed row is `landed` whatever
/// else it holds. `derive_outcomes` runs it on every row, and a row whose `outcome_rule` is below `?1`
/// (`OUTCOME_RULE`) keeps its stored outcome until the current rule reparses it. A lane whose deliverable was a
/// verdict is `verdict` whatever it wrote, so the class wins over `read-only`, `pushed-elsewhere`, `blocked` and
/// `ready`, while `landed`, `merged-by-parent`, a failed, cancelled or budget state, and `running` still win over it;
/// the branch needs no transcript fact, so `outcome_rule` does not defer it.
const SET_OUTCOME: &str = "
UPDATE lane_runs SET outcome = derived.outcome FROM (SELECT lane, CASE
  WHEN landed = 1 THEN 'landed'
  WHEN delivered_by IS NOT NULL THEN 'merged-by-parent'
  WHEN state IN ('failed', 'cancelled', 'budget') THEN state
  WHEN state = 'running' THEN 'running'
  WHEN lane IN (SELECT r.lane FROM review_runs r WHERE r.verdict_line IS NOT NULL AND r.verdict_line <> '')
    OR lane IN (SELECT v.lane FROM verdict v WHERE v.lane IS NOT NULL AND UPPER(TRIM(v.reason)) IN ('PASS', 'FAIL', 'BLOCKED'))
    THEN 'verdict'
  WHEN outcome_rule < ?1 THEN outcome
  WHEN report_blocked = 1 OR accepted_yield = 'blocked' THEN 'blocked'
  WHEN seat_write = 0 OR report_routine = 1 THEN 'read-only'
  WHEN pushed_to IS NOT NULL OR pr_url IS NOT NULL THEN 'pushed-elsewhere'
  WHEN ready_sha IS NOT NULL THEN 'ready'
  WHEN accepted_yield = 'yielded' THEN 'yielded'
  WHEN accepted_yield = 'last-message' THEN 'last-message'
  ELSE 'no-result'
END AS outcome FROM lane_runs) AS derived
WHERE lane_runs.lane = derived.lane AND lane_runs.outcome IS NOT derived.outcome";

/// Gives a `no-result` row its reason in `error`, where a row with no error holds none, and clears that reason from a
/// row whose outcome has moved off `no-result`. It leaves `outcome` as it is.
const SET_NO_RESULT_ERROR: &str = "
UPDATE lane_runs SET error = CASE WHEN outcome = 'no-result'
  THEN 'no-result: state ' || COALESCE(state,'unknown') || ' with no push, PR, delivery or landing' END
WHERE (outcome = 'no-result' AND (error IS NULL OR error = ''))
   OR (outcome <> 'no-result' AND error LIKE 'no-result: state %')";

/// The revision of the lane outcome rules (`lane_runs.outcome_rule`). A row an older rule derived, or none, has
/// a lower one, and its transcript is read once more. Rule 3 adds the `verdict` class.
/// Rule 4 reads a report's classification line wherever it opens, and reads the report the lane delivered
/// (`shown_report`, the reader `lane_runs.report` is backfilled from) instead of the store's copy of it.
/// Rule 5 classifies a lane row built from its store record alone too, so a lane whose transcript was not
/// archived stops reading `no-result`.
/// Rule 6 accepts the whole-line bold form opener markdown writes (`**ROUTINE: ...**`).
/// Rule 7 re-reads each lane transcript once more, clearing its stored report so the backfill
/// refills it from the transcript under the current marker. Rule 8 stamps `yielded`/`blocked` accepted yields.
/// Rule 9 writes `yielded` only for a `yield` call: a last message taken as the report is `last-message`. A stored
/// `yielded` from a rule before 9 is not kept over a fresh derivation (`keep_named_row`).
const OUTCOME_RULE: i64 = 9;

/// Clears one archived file's checkpoint, so the walk that follows takes it as changed and parses it once,
/// which derives the outcome under the current rule. `reset_unoutcomed` picks the files.
const RESET_UNOUTCOMED: &str = "
UPDATE archived_file SET mtime_ms = -1, parsed_bytes = 0, head_hash = '', tail_hash = ''
WHERE path = ?1";

/// Whether a row on the same transcript (with or without `.zst`) already holds `OUTCOME_RULE`.
const SETTLED_SIBLING: &str = "SELECT EXISTS (SELECT 1 FROM lane_runs WHERE outcome_rule = ?1 AND transcript IN (?2, ?3))";

/// Brings each lane transcript whose outcome predates `OUTCOME_RULE` up to date, in path order, within
/// `backfill_bytes` of archived size per pass. A plain file has its checkpoint reset for the walk. A file
/// only compressed is read here and only the rows' outcome inputs are written: archiving the `.zst` would
/// store every message a second time. A row and its checkpoint may name the file with or without `.zst`.
/// The first is always taken, so a pass makes progress; the rest wait for a later pass, as does a file that
/// cannot be read.
fn reset_unoutcomed(conn: &Connection, inputs: &Inputs, report: &mut Report) -> anyhow::Result<()> {
    let mut statement = conn.prepare(
        "SELECT f.path, f.size FROM archived_file f \
         WHERE f.path IN (SELECT transcript FROM lane_runs WHERE outcome IS NULL OR outcome_rule <> ?1) \
         OR f.path IN (SELECT CASE WHEN transcript LIKE '%.zst' THEN substr(transcript, 1, length(transcript) - 4) \
         ELSE transcript || '.zst' END FROM lane_runs WHERE outcome IS NULL OR outcome_rule <> ?1) \
         ORDER BY f.path",
    )?;
    let pending: Vec<(String, i64)> = statement
        .query_map(params![OUTCOME_RULE], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    drop(statement);
    let mut used = 0_u64;
    let mut lane_by_path = None;
    for (path, size) in pending {
        let Some(found) = resolve_transcript(Path::new(&path)) else {
            continue;
        };
        let size = u64::try_from(size)?;
        // A stale row that shares its transcript with a settled row gets no reset: the reset never settles it,
        // so each pass only re-parsed the same file.
        let plain = path.strip_suffix(COMPRESSED_SUFFIX).unwrap_or(path.as_str()).to_owned();
        let compressed = format!("{plain}{COMPRESSED_SUFFIX}");
        let settled: bool = conn.query_row(SETTLED_SIBLING, params![OUTCOME_RULE, plain, compressed], |row| row.get(0))?;
        if settled {
            continue;
        }
        if used > 0 && used + size > inputs.backfill_bytes {
            break;
        }
        if found == Path::new(&path) && !path.ends_with(COMPRESSED_SUFFIX) {
            used += size;
            conn.execute(RESET_UNOUTCOMED, params![path])?;
            continue;
        }
        let lane_by_path: &HashMap<PathBuf, String> = lane_by_path.get_or_insert_with(|| lanes_by_transcript(&inputs.lanes));
        let record = fs::canonicalize(&found)
            .ok()
            .and_then(|found| lane_by_path.get(&plain_path(&found)))
            .and_then(|lane| inputs.lanes.iter().rev().find(|record| &record.id == lane));
        let run = SessionManager::open_read_only_lenient(&found).and_then(|manager| {
            // The ledger, the children, the source and the workspace feed none of the columns written here.
            lane_run(&LaneInput {
                playbook_of: inputs.playbook_of,
                path: Path::new(&path),
                source: "",
                workspace: String::new(),
                manager: &manager,
                record,
                ledger: None,
                children: &[],
                reviewer_seat: &inputs.reviewer_seat,
                wait_log: inputs.wait_log.as_deref(),
            })
        });
        let mut run = match run {
            Ok(run) => run,
            Err(error) => {
                report
                    .warnings
                    .push(format!("lane outcome backfill {}: {error:#}", found.display()));
                continue;
            }
        };
        used += size;
        report.parsed.record(size);
        if record.is_none() {
            keep_stored_identity(conn, &mut run)?;
        }
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        write_outcome_inputs(&tx, &run)?;
        commit_then_leave_gap(tx, locked)?;
    }
    Ok(())
}

/// Derives each lane row's `outcome` (an earlier issue). With a master repo, the git cache comes first: for each
/// unlanded row whose inputs changed since its `outcome_basis`, or whose sha was missing when a ref has since moved,
/// and each landed row that has no `outcome_check` yet,
/// `delivered_by` is the parent's or grandparent's sha that the lane's claimed head or READY sha is an ancestor of,
/// and `pushed_to` is the first claim repo that holds a READY sha the master repo does not. A short sha stands for the
/// commit it names. On a landed row both only fill an empty column: a stored value is never changed. The outcome CASE runs
/// after the cache on every row, and a git error is returned only after it, so every row still gets its outcome.
fn derive_outcomes(
    conn: &Connection,
    master_repo: Option<&Path>,
    claim_repos: &[PathBuf],
) -> anyhow::Result<()> {
    let cache = match master_repo {
        Some(repo) => cache_git_outcomes(conn, repo, claim_repos),
        None => Ok(()),
    };
    conn.execute(SET_OUTCOME, params![OUTCOME_RULE])?;
    conn.execute(SET_NO_RESULT_ERROR, [])?;
    lane_run::reconcile_landed(conn)?;
    cache
}

fn cache_git_outcomes(
    conn: &Connection,
    repo: &Path,
    claim_repos: &[PathBuf],
) -> anyhow::Result<()> {
    // Columns 0..=8 are the lane's, its parent's and its grandparent's facts (NULL as ''); column 9 is the
    // basis the cache was last computed under, column 10 the check (`outcome_check`) that basis was checked with,
    // and columns 11 and 12 the stored `delivered_by` and `pushed_to`. A landed row is derived once, when it has no
    // check: it landed before its first derivation, or a repair rebuilt it (`CARRY_SESSION_ROW`). It may also have
    // derived its delivery before the check existed, from parent shas since moved on, so the write below keeps that.
    let mut statement = conn.prepare(
        "SELECT l.lane, COALESCE(l.claimed_head, ''), COALESCE(l.ready_sha, ''), COALESCE(p.ready_sha, ''), \
         COALESCE(p.landed_sha, ''), COALESCE(p.head, ''), COALESCE(g.ready_sha, ''), \
         COALESCE(g.landed_sha, ''), COALESCE(g.head, ''), COALESCE(l.outcome_basis, ''), \
         COALESCE(l.outcome_check, ''), COALESCE(l.delivered_by, ''), COALESCE(l.pushed_to, '') \
         FROM lane_runs l \
         LEFT JOIN lane_runs p ON p.lane = l.parent \
         LEFT JOIN lane_runs g ON g.lane = p.parent \
         WHERE l.landed = 0 OR l.outcome_check IS NULL",
    )?;
    let rows: Vec<Vec<String>> = statement
        .query_map([], |row| {
            (0..13)
                .map(|index| row.get(index))
                .collect::<rusqlite::Result<Vec<String>>>()
        })?
        .collect::<rusqlite::Result<_>>()?;
    if rows.is_empty() {
        return Ok(());
    }
    // The fingerprint is the master repo's ref set, stored once in `outcome_refs`: a new or moved ref derives each
    // unknown row again. A repo git cannot read has the fingerprint of no refs and holds no sha.
    let (_, refs) = git_run(repo, &["for-each-ref", "--format=%(objectname)"], "")?;
    let fingerprint = sha256_hex(refs.as_bytes());
    let checked_refs: Option<String> = conn
        .query_row("SELECT fingerprint FROM outcome_refs WHERE id = 1", [], |row| row.get(0))
        .optional()?;
    let refs_moved = checked_refs.as_ref() != Some(&fingerprint);
    let mut pending = Vec::new();
    let mut unknown = Vec::new();
    for row in rows {
        let mut basis = repo.to_string_lossy().into_owned();
        for claim in claim_repos {
            basis.push('\n');
            basis.push_str(&claim.to_string_lossy());
        }
        for value in &row[1..9] {
            basis.push('\n');
            basis.push_str(value);
        }
        // A short sha was once compared as text, so a row that holds one and was checked then has a basis without
        // this mark and is derived once more.
        if row[1..9].iter().any(|sha| !sha.is_empty() && sha.len() < 40) {
            basis.push_str("\nshort");
        }
        let check = sha256_hex(basis.as_bytes());
        // An unknown row's basis is never written, so its check holds it. A known row whose basis is unchanged
        // keeps its delivery, which depends only on its 8 named shas. Any other row (basis changed, or no check
        // yet) is derived again.
        match row[10].strip_prefix("unknown ") {
            Some(stored) => {
                if refs_moved || stored != check {
                    pending.push((row, basis, check));
                }
            }
            None if !row[10].is_empty() && row[9] == basis => {}
            None => pending.push((row, basis, check)),
        }
    }
    let mut updates = Vec::new();
    if !pending.is_empty() {
        // Every sha the pending rows name is checked in the master repo by one `cat-file --batch-check`.
        let mut shas = BTreeSet::new();
        for (row, _, _) in &pending {
            shas.extend(row[1..9].iter().map(String::as_str).filter(|sha| !sha.is_empty()));
        }
        let in_repo = commit_ids(repo, &shas)?;
        // A row with a head or parent this clone lacks is unknown, not absent: its delivery is left as it was, and its
        // check marks it unknown, so it is derived again when the refs or its basis change. A READY sha missing
        // here is the pushed-elsewhere case, so it is not checked for that.
        let mut known = Vec::new();
        for (row, basis, check) in pending {
            // A claimed head that is the READY sha is the pushed-elsewhere case, so it is exempt like the READY sha.
            let head_unknown = row[1] != row[2] && !row[1].is_empty() && !in_repo.contains_key(row[1].as_str());
            let unknown_row = head_unknown
                || row[3..9]
                    .iter()
                    .any(|sha| !sha.is_empty() && !in_repo.contains_key(sha.as_str()));
            if unknown_row {
                let unknown_check = format!("unknown {check}");
                if unknown_check != row[10] {
                    unknown.push((row[0].clone(), unknown_check));
                }
            } else {
                known.push((row, basis, check));
            }
        }
        if !known.is_empty() {
            // The `rev-list` walk names full ids, so a stored short sha is looked up by the id it names. One the repo
            // lacks (an empty one, or a READY sha held only by a claim repo) has none and reaches nothing.
            let id = |sha: &str| in_repo.get(sha).map(String::as_str);
            let tips: BTreeSet<&str> = known
                .iter()
                .flat_map(|(row, _, _)| row[3..9].iter().filter_map(|sha| id(sha)))
                .collect();
            let children: BTreeSet<&str> = known
                .iter()
                .flat_map(|(row, _, _)| [&row[1], &row[2]].into_iter().filter_map(|sha| id(sha)))
                .collect();
            let reach = reach_sets(repo, &tips, &children)?;
            let readies: BTreeSet<&str> = known
                .iter()
                .map(|(row, _, _)| row[2].as_str())
                .filter(|sha| !sha.is_empty() && !in_repo.contains_key(*sha))
                .collect();
            let claims: Vec<HashSet<String>> = if readies.is_empty() {
                Vec::new()
            } else {
                claim_repos
                    .iter()
                    .map(|claim| commits_present(claim, &readies))
                    .collect::<anyhow::Result<_>>()?
            };
            for (row, basis, check) in &known {
                let (lane, head, ready) = (&row[0], &row[1], &row[2]);
                let lane_children: Vec<&str> = [head, ready].into_iter().filter_map(|sha| id(sha)).collect();
                let delivered = row[3..9]
                    .iter()
                    .find(|parent| id(parent).is_some_and(|tip| lane_children.iter().any(|child| reach.reaches(tip, child))))
                    .cloned();
                let pushed = if ready.is_empty() || in_repo.contains_key(ready.as_str()) {
                    None
                } else {
                    claim_repos
                        .iter()
                        .zip(&claims)
                        .find(|(_, held)| held.contains(ready.as_str()))
                        .map(|(claim, _)| claim.to_string_lossy().into_owned())
                };
                // Skip an update that would write back the values the row already holds.
                if delivered.as_deref().unwrap_or("") != row[11]
                    || pushed.as_deref().unwrap_or("") != row[12]
                    || basis != &row[9]
                    || check != &row[10]
                {
                    updates.push((lane.clone(), delivered, pushed, basis.clone(), check.clone()));
                }
            }
        }
    }
    if updates.is_empty() && unknown.is_empty() && !refs_moved {
        return Ok(());
    }
    // The refs are recorded in the transaction that writes the rows, so a pass that stops here leaves them moved.
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    for (lane, delivered, pushed, basis, check) in updates {
        tx.execute(
            "UPDATE lane_runs SET delivered_by = CASE WHEN landed = 1 THEN COALESCE(delivered_by, ?1) ELSE ?1 END, \
             pushed_to = CASE WHEN landed = 1 THEN COALESCE(pushed_to, ?2) ELSE ?2 END, outcome_basis = ?3, \
             outcome_check = ?4 WHERE lane = ?5",
            params![delivered, pushed, basis, check, lane],
        )?;
    }
    for (lane, check) in unknown {
        tx.execute(
            "UPDATE lane_runs SET outcome_check = ?1 WHERE lane = ?2",
            params![check, lane],
        )?;
    }
    tx.execute(
        "INSERT INTO outcome_refs (id, fingerprint) VALUES (1, ?1) \
         ON CONFLICT (id) DO UPDATE SET fingerprint = ?1 WHERE fingerprint IS NOT ?1",
        params![fingerprint],
    )?;
    tx.commit()?;
    Ok(())
}

/// The shas of `shas` that `repo` holds as a commit. A repo git cannot read holds none.
fn commits_present(repo: &Path, shas: &BTreeSet<&str>) -> anyhow::Result<HashSet<String>> {
    Ok(commit_ids(repo, shas)?.into_keys().collect())
}

/// The full id of each of `shas` that `repo` holds as a commit, keyed by the sha as given, from one
/// `git cat-file --batch-check` process. A short sha that names one commit resolves to it; an ambiguous one is left
/// out. A repo git cannot read holds none.
fn commit_ids(repo: &Path, shas: &BTreeSet<&str>) -> anyhow::Result<HashMap<String, String>> {
    if shas.is_empty() {
        return Ok(HashMap::new());
    }
    let input: String = shas.iter().map(|sha| format!("{sha}^{{commit}}\n")).collect();
    let (ok, output) = git_run(repo, &["cat-file", "--batch-check"], &input)?;
    if !ok {
        return Ok(HashMap::new());
    }
    // One output line per input line: `<oid> commit <size>` for a commit, `<input> missing` or `<input> ambiguous`
    // otherwise.
    Ok(shas
        .iter()
        .zip(output.lines())
        .filter_map(|(sha, line)| {
            let mut fields = line.split(' ');
            let oid = fields.next()?;
            (fields.next() == Some("commit")).then(|| ((*sha).to_owned(), oid.to_owned()))
        })
        .collect())
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// `git -C <repo> <args>` with `stdin` piped in: whether it exits 0, and its stdout. Its stderr is discarded; a git
/// that cannot start is an error. `GIT_NO_LAZY_FETCH` stops a partial clone from fetching an object it lacks: a sha
/// the repo does not hold is simply absent, and a fetch from the promisor remote held the reconcile for minutes.
fn git_run(repo: &Path, args: &[&str], stdin: &str) -> anyhow::Result<(bool, String)> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot run git in {}", repo.display()))?;
    let mut pipe = child.stdin.take().context("git stdin is not piped")?;
    // The input is written on its own thread, so a large listing cannot fill stdout while git waits for stdin.
    let (written, output) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || std::io::Write::write_all(&mut pipe, stdin.as_bytes()));
        let output = child.wait_with_output();
        (writer.join(), output)
    });
    let output = output.with_context(|| format!("cannot run git in {}", repo.display()))?;
    if !output.status.success() {
        return Ok((false, String::new()));
    }
    written.map_err(|_| anyhow::anyhow!("git stdin writer panicked"))??;
    Ok((true, String::from_utf8_lossy(&output.stdout).into_owned()))
}

/// Summary statistics of one column over a group of lane runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stats {
    pub mean: f64,
    pub median: f64,
    pub p90: i64,
    pub total: i64,
}

/// The value at nearest rank `ceil(percent * n / 100)` of `values` (1-based), or `None` when
/// `values` is empty or `percent` is 0. `stats` uses percent 90 for p90.
pub fn nearest_rank(values: &[i64], percent: usize) -> Option<i64> {
    if values.is_empty() || percent == 0 {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let rank = (n * percent).div_ceil(100);
    sorted.get(rank - 1).copied()
}

/// The statistics of `values`, or `None` when there are none. The median is the middle value, or the
/// mean of the two middle values; p90 is the nearest-rank value at percent 90.
pub fn stats(values: &[i64]) -> Option<Stats> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let total: i64 = sorted.iter().sum();
    let median = if n % 2 == 1 {
        sorted[n / 2] as f64
    } else {
        (sorted[n / 2 - 1] as f64 + sorted[n / 2] as f64) / 2.0
    };
    Some(Stats {
        mean: total as f64 / n as f64,
        median,
        p90: nearest_rank(values, 90)?,
        total,
    })
}

/// What the command line adds to one run. The daemon's interval adds only `own_root_only`.
#[derive(Debug, Default)]
pub struct Flags<'a> {
    pub session_dir: Option<&'a Path>,
    /// `NAME=PATH` entries, which replace a source of the same name.
    pub roots: &'a [String],
    pub roles: Option<&'a str>,
    /// The lane records the caller holds for the lanes whose transcripts this pass walks. The
    /// daemon passes its registry rows; a caller with no lane store passes none, and the rows
    /// fall back to what the transcript and the spawn ledger hold.
    pub lanes: &'a [LaneRecord],
    /// The daemon's interval passes true so a start pass over every external root never costs a daemon its idle memory (an earlier issue); the command walks them.
    pub own_root_only: bool,
    /// The caller's bound on the wait for another archive run's lock, in seconds; the wait is also
    /// bounded by sessionSearch.archiveSecs, whichever is shorter. None is no wait: one immediate
    /// probe, and a held lock is a skip.
    pub lock_wait_secs: Option<u64>,
    /// Lanes whose review verdicts this pass ingests before the full pass: a settled reviewer's
    /// verdict is visible to the review gate within this pass rather than at the next one.
    pub target_lanes: &'a [String],
}

/// Per-phase pass timings (ms); `archive_loop::pass` prints the `session archive phases:` line.
#[derive(Debug, Default, Clone, Copy)]
pub struct PhaseTimings {
    /// `archive`: walk every source root, checkpoint changed files, ingest each winning copy.
    pub walk: u64,
    /// `run`: metrics index catch-up (`index::catch_up`) before the archive opens.
    pub metrics_catchup: u64,
    /// `archive`: program-tables import (`program_import::import`).
    pub program_tables: u64,
    /// `archive`: TSV tail — builds, gate steps, capacity samples, landings.
    pub tsv_imports: u64,
    /// `run`: waiting for the archive flock.
    pub lock_wait: u64,
    /// `run`: flock taken until the pass's archive writes are done; the judge calls run after the flock
    /// is dropped and are not in it. Overlaps the other phases, so `other` excludes it.
    pub lock_held: u64,
    /// `run`: metrics index open and hit re-key, without `metrics_catchup`.
    pub index_open: u64,
    /// `run`: archive open, re-keys, targeted review lanes and the lane records read.
    pub archive_open: u64,
    /// `archive`: lane rows, lane backfills, review runs, verdicts, reports and READY shas.
    pub lane_rows: u64,
    /// `archive`: model-call rows copied from the metrics database.
    pub usage: u64,
    /// `archive` and `run`: `docRoots`, `docs/` and `kb.dir` documents, then their tags.
    pub docs: u64,
    /// `archive`: landed marks, judge and parent units, lane outcomes.
    pub lane_outcomes: u64,
    /// `run`: ask records and their outcome backfill.
    pub ask_records: u64,
    /// `run`: the tool row prune.
    pub tool_prune: u64,
    /// `run`: the full-text index merge, when due.
    pub fts_merge: u64,
    /// `run`: returning free archive pages (incremental vacuum).
    pub vacuum: u64,
    /// `run`: counting the archive totals.
    pub totals: u64,
    /// `run`: the write-ahead log truncate.
    pub wal_truncate: u64,
}

/// What one `run` did.
pub struct RunOutput {
    pub path: PathBuf,
    pub phases: PhaseTimings,
    pub report: Report,
    pub totals: Totals,
    /// Lines the command prints as `frank: <note>`.
    pub notes: Vec<String>,
}

/// The roles an archive run with no flag uses.
pub fn archive_roles(settings: &frank_settings::Settings) -> Vec<String> {
    default_roles(settings)
}

/// The lock file one archive pass takes: `<archive>.lock` beside the archive.
pub fn pass_lock_path(archive: &Path) -> PathBuf {
    let mut name = archive.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// The lock file the ask judging of one pass takes: `<archive>.judge.lock` beside the archive.
fn judge_lock_path(archive: &Path) -> PathBuf {
    let mut name = archive.as_os_str().to_owned();
    name.push(".judge.lock");
    PathBuf::from(name)
}

/// The number of redaction tombstones; 0 before the first redaction creates the table.
fn redaction_count(conn: &Connection) -> rusqlite::Result<i64> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'redacted_message')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(0);
    }
    conn.query_row("SELECT count(*) FROM redacted_message", [], |row| row.get(0))
}

/// A judge that refuses once a redaction lands after `baseline` was read: judging runs without the
/// pass lock, so the loaded text may be one `frank sessions redact` has since removed.
struct RedactionGuardedJudge {
    inner: Box<dyn frank_judge::Judge>,
    conn: std::sync::Mutex<Connection>,
    baseline: i64,
}

impl RedactionGuardedJudge {
    fn check(&self) -> anyhow::Result<()> {
        let conn = self.conn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = redaction_count(&conn).context("count the redacted messages")?;
        if count != self.baseline {
            bail!("a redaction landed while judging; the next pass will judge");
        }
        Ok(())
    }
}

impl frank_judge::Judge for RedactionGuardedJudge {
    fn judge(&self, state: &str, questions: &[frank_judge::Question]) -> anyhow::Result<Vec<frank_judge::Answer>> {
        // Before: the text is not sent. After: an answer that straddled a redaction is discarded.
        self.check()?;
        let answers = self.inner.judge(state, questions)?;
        self.check()?;
        Ok(answers)
    }
}

/// One incremental archive pass from the settings: bring the metrics index up to date, then write
/// the sessions, usage rows, documents and program tables into the archive. The metrics index only
/// feeds the usage rows, so a failure to open or ingest it is a warning and the messages are still
/// archived. A metrics index that cannot be read is a warning. A lock or a constraint on a
/// `usage_events` write is a lost row, so the pass exits 1 for it like any other lost write.
pub fn run(env: &RunEnv<'_>, flags: &Flags, now_ms: i64) -> anyhow::Result<RunOutput> {
    let settings = env.settings.get::<SessionSearchSettings>();
    let root = match env.session_root {
        Some(pinned) => pinned.to_path_buf(),
        None => sessions_root(env, flags.session_dir)?,
    };
    // `vault=PATH` names the vault the bake-off TSVs are read under; it is not a session-transcript root.
    let bakeoff_vault = flags.roots.iter().rev().find_map(|flag| flag.strip_prefix("vault=")).map(PathBuf::from);
    let session_roots: Vec<String> = flags.roots.iter().filter(|flag| !flag.starts_with("vault=")).cloned().collect();
    let sources = sources(env.settings, &root, &session_roots, flags.own_root_only)?;
    let roles = roles(env.settings, flags.roles)?;
    let path = match env.archive_path {
        Some(pinned) => pinned.to_path_buf(),
        None => archive_path(env.agent_dir, settings.archive_path.as_deref())?,
    };
    // One run at a time: a concurrent run loses writes to the lock yet exits 0, so a run waits
    // for the holder (command and daemon alike; the guard frees the flock on every exit). Past
    // lock_wait_secs (bounded by archiveSecs) it skips instead of hanging; no wait: first probe.
    let lock_path = pass_lock_path(&path);
    let bound_secs = flags.lock_wait_secs.map_or(0, |secs| secs.min(settings.archive_secs));
    let bound = Duration::from_secs(bound_secs);
    let mut phases = PhaseTimings::default();
    let started = Instant::now();
    let mut contended = false;
    // Nonblocking first probe (zero bound: one try). Sleeps clamp to the time left, deadline
    // rechecked after; a retry winning past the bound gives the lock back (skip path).
    let lock = loop {
        match frank_rpc::daemon::FileLock::try_exclusive(&lock_path) {
            Ok(lock) if !contended || started.elapsed() < bound => break Some(lock),
            Ok(_) => break None,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        let remaining = bound.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break None;
        }
        contended = true;
        std::thread::sleep(remaining.min(LOCK_POLL));
        if started.elapsed() >= bound {
            break None;
        }
    };
    phases.lock_wait = started.elapsed().as_millis() as u64;
    let Some(pass_lock) = lock else {
        phases.lock_held = phases.lock_wait;
        let held = format!("archive skipped: another archive run holds {}", lock_path.display());
        let mut notes = vec![match flags.lock_wait_secs {
            Some(_) => format!("{held} after waiting {bound_secs}s"), None => held }];
        // The skip writes nothing: no/zero-wait callers return at once; a waited skip reads totals
        // within the bound, failures leaving them zero with a note.
        let totals = if flags.lock_wait_secs.is_none() || bound_secs == 0 {
            Totals::default()
        } else {
            open_read_only_at(&path, 0)
                .map_err(anyhow::Error::from)
                .and_then(|conn| totals(&conn, Some(started + bound)))
                .unwrap_or_else(|error| {
                    notes.push(format!("archive skipped: its totals could not be read: {error:#}"));
                    Totals::default()
                })
        };
        return Ok(RunOutput { path, phases, report: Report { phases, ..Report::default() },
                               totals, notes });
    };
    let lock_acquired = Instant::now();
    // A wait for the lock moves the clock: live sessions are classified at the time this pass runs.
    let now_ms = now_ms.max(i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX));
    let mut notes = Vec::new();
    if contended {
        notes.push(format!("archive waited {:.1}s for another archive run holding {}",
                           started.elapsed().as_secs_f64(), lock_path.display()));
    }
    let mut index_warnings = Vec::new();
    let mut index_parsed = index::ParseCount::default();
    // Each write the pass cannot make is pushed here as it fails, so a warning that a later step
    // replaces cannot take its lost row with it.
    let mut lost: Vec<LostRow> = Vec::new();
    let mut location = index::Location::of(env.agent_dir, env.global);
    if let Some(index_path) = env.index_path {
        // Absolute resolves to itself (ingestion/usage reach the prune's file); `PathBuf` raw.
        location.metrics_db = Some(index_path.to_path_buf());
    }
    // A background writer: it waits like the call writer, or one collision aborts the catch-up
    // and leaves every remaining session file unindexed.
    location.busy_timeout_ms = location.busy_timeout_ms.max(index::WRITER_BUSY_TIMEOUT_MS);
    let index_started = Instant::now();
    match location.open() {
        Ok(Store {
            conn,
            notes: opened,
        }) => {
            notes.extend(opened);
            // The picker's parts (search rows too; quiet sessions searchable next pass).
            let mut parts = index::Parts::of(env.settings);
            if let Some(metrics) = env.metrics_enabled {
                parts.metrics = metrics;
            }
            let catch_up_started = Instant::now();
            let caught_up = index::catch_up(&conn, &root, parts,
                                            settings.backfill_bytes_per_pass);
            phases.metrics_catchup = catch_up_started.elapsed().as_millis() as u64;
            match caught_up {
                Ok(caught_up) => {
                    // The pass is a step of the index the requests read.
                    index::record_catch_up(&conn);
                    index_warnings = caught_up.warnings;
                    index_parsed = caught_up.parsed;
                }
                Err(error) => {
                    index_warnings.push(format!("metrics index: {error:#}"));
                }
            }
        }
        Err(error) => {
            index_warnings.push(format!("metrics index: {error:#}"));
        }
    }
    phases.index_open = (index_started.elapsed().as_millis() as u64).saturating_sub(phases.metrics_catchup);
    let gate = env.settings.get::<GateSettings>();
    let landings_file = {
        let file = expand_path(&gate.landings_file)?;
        if file.is_relative() {
            env.agent_dir.join(file)
        } else {
            file
        }
    };
    let program = env.settings.get::<ProgramSettings>();
    let program_sources = program_import::Sources::from_settings(program, env.cwd);
    let master_repo = match &program_sources {
        Ok(resolved) => Some((resolved.repo.clone(), frank_settings::land::trunk_ref(env.settings))),
        Err(error) => {
            index_warnings.push(format!("program sources: {error:#}"));
            None
        }
    };
    let program = if program.store.as_deref().is_some_and(|text| !text.trim().is_empty()) {
        program_sources.ok()
    } else { None };
    let doc_roots = settings
        .doc_roots
        .iter()
        .map(|text| {
            let path = expand_path(text)?;
            Ok(if path.is_relative() {
                env.agent_dir.join(path)
            } else {
                path
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let claim_repos = match env
        .settings
        .get::<TaskSettings>()
        .claim_repo_paths(env.agent_dir)
    {
        Ok(paths) => paths,
        Err(error) => {
            index_warnings.push(format!("claim repos: {error:#}"));
            Vec::new()
        }
    };
    let archive_open_started = Instant::now();
    let db = open_derived(&path, settings.archive_busy_timeout_ms).context("open the archive")?;
    // The cutoff is computed first, so an overflowing retention window fails the pass before any write.
    let tool_cutoff = tool_prune::cutoff_ms(settings.tool_row_retention_days, now_ms)
        .context("prune the tool rows")?;
    // The prune floor/mark and the path re-key are not derived from the transcripts: commit them at
    // SQLite's default `FULL` like `open`, and return to `NORMAL` for the derived ingest below.
    with_full_durability(&db, || {
        tool_prune::before_ingest(&db, settings.tool_row_retention_days, tool_cutoff)
            .context("lower or clear the tool row floor")?;
        notes.push(path_alias::note(
            "sessions",
            &path_alias::rekey_archived(&db, env.agent_dir)
                .context("re-key the archived rows to this agent dir")?,
        ));
        notes.push(path_alias::note(
            "messages",
            &path_alias::rekey_messages(&db, env.agent_dir)
                .context("re-key the message rows to this agent dir")?,
        ));
        Ok(())
    })?;
    // A targeted lane list ingests those reviewers' verdicts first, so the gate reads them in
    // this pass even when no `lane_runs` row exists yet to key on. A lane this pass cannot
    // resolve writes nothing and is named in the notes, never an error.
    if !flags.target_lanes.is_empty() {
        let reviewer_seat = env.settings.get::<LanesSettings>().review_seat.clone();
        let records = lanes_tsv::lanes_tsv_records(env.agent_dir, env.settings);
        store_run_windows(&db, &records).context("store the lane run windows")?;
        for lane in flags.target_lanes {
            let record = records.iter().rev().find(|r| &r.id == lane && r.transcript.is_some());
            let transcript = match record.and_then(|r| r.transcript.as_deref()) {
                Some(text) if !text.is_empty() => Some(PathBuf::from(text)),
                _ => db
                    .query_row(
                        "SELECT transcript FROM lane_runs WHERE lane = ?1",
                        params![lane],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                    .map(PathBuf::from),
            };
            let Some(transcript) = transcript else {
                notes.push(format!("lane {lane}: no transcript on record, nothing ingested"));
                continue;
            };
            match ingest_review_lane(
                &db,
                lane,
                &transcript,
                None,
                record,
                &reviewer_seat,
                env.playbook_of, None,
            ) {
                Ok(ReviewIngestOutcome::Ingested) => {
                    notes.push(format!("lane {lane}: review row ingested"))
                }
                Ok(ReviewIngestOutcome::NotApplicable) => notes.push(format!(
                    "lane {lane}: no review row to ingest (no lane_runs row, not the reviewer seat, a torn transcript preserving a stored verdict, or a stale-running guard), nothing ingested"
                )),
                Ok(ReviewIngestOutcome::Failed(error)) => notes.push(format!(
                    "lane {lane}: transcript unreadable, nothing ingested: {error:#}"
                )),
                Err(error) => notes.push(format!("lane {lane}: review ingest failed: {error:#}")),
            }
        }
    }
    let bakeoff_vault = bakeoff_vault
        .or_else(|| bakeoff::default_vault(master_repo.as_ref().map(|(repo, _)| repo.as_path())));
    let inputs = Inputs {
        sources,
        roles,
        metrics_db: location.path()?,
        doc_roots,
        program,
        master_repo,
        claim_repos,
        landings_file: Some(landings_file),
        agent_dir: env.agent_dir.to_path_buf(),
        bakeoff_vault,
        data_dir: Some(env.agent_dir.join("data")),
        lanes: if flags.lanes.is_empty() {
            // A caller that has no lane records in hand reads the daemon's store here, so the
            // command and the daemon's interval keep one reader of `lanes.tsv`.
            lanes_tsv::lanes_tsv_records(env.agent_dir, env.settings)
        } else {
            flags.lanes.to_vec()
        },
        reviewer_seat: env.settings.get::<LanesSettings>().review_seat.clone(),
        wait_log: lane_waits::wait_log_path(env.settings, env.agent_dir),
        verifier_seat: env.settings.get::<LanesSettings>().verifier_seat.clone(),
        backfill_bytes: settings.backfill_bytes_per_pass,
        report_page_bytes: env.settings.get::<LanesSettings>().report_page_bytes,
        playbook_of: env.playbook_of,
    };
    phases.archive_open = archive_open_started.elapsed().as_millis() as u64;
    let mut report =
        archive(&db, &inputs, now_ms).context("ingest the sessions into the archive")?;
    // On stderr, which the command shows and the daemon copies to `daemon.log`.
    if let Some(line) = report.lane_repair.line() {
        eprintln!("frank: {line}");
    }
    // The project's `docs/` and then `kb.dir` are indexed after the `docRoots` roots.
    // They claim nothing, so they never relabel a row a `docRoots` root owns. An empty `kb.dir` (the default)
    // names no kb folder, so only `docs/` is added.
    let mut kb_roots = vec![env.cwd.join(KB_DOCS_DIR)];
    let kb_dir = &env.settings.get::<KbSettings>().dir;
    if !kb_dir.trim().is_empty() {
        let dir = expand_path(kb_dir)?;
        kb_roots.push(if dir.is_relative() { env.cwd.join(dir) } else { dir });
    }
    // A `kb.dir` that names `docs` twice would index, and count, the same root twice.
    kb_roots.dedup();
    let docs_started = Instant::now();
    for root in &kb_roots {
        if let Err(error) = archive_docs(&db, root, None, now_ms, &mut report) {
            if let Some(cause) = LostCause::of_error(&error) {
                push_lost(&mut lost, format!("documents under {}", root.display()), cause);
            }
            report
                .warnings
                .push(format!("documents under {}: {error:#}", root.display()));
        }
    }
    // After the last document is stored: the tags come from the `doc` rows of every root.
    if let Err(error) = doc_tags::refresh(&db) {
        lose_or_warn(&mut report, "document tags", &error);
    }
    report.phases.docs += docs_started.elapsed().as_millis() as u64;
    // After `archive` has settled each lane's facts and outcome for this pass.
    if let Err(error) = lane_tags::refresh(&db) {
        lose_or_warn(&mut report, "lane tags", &error);
    }
    // Built here and not at open: a large archive takes a while, and a search reads it the old way until then.
    if let Err(error) = search::build_root_index(&db) {
        lose_or_warn(&mut report, "root chat search index", &error.into());
    }
    // A step of the ingest that cannot write reports it as a warning and its own answer is a
    // skip; a lock there is counted here so it is not passed off as a skip. The usage copy records
    // its failed writes as it makes them, with the same write name, so `push_lost` keeps one row.
    // Its source warnings carry no SQLite text, so they are never read as a lock here.
    for warning in &report.warnings {
        if let Some(write) = locked_write(warning) {
            push_lost(&mut lost, write, LostCause::DatabaseLock);
        }
    }
    report.warnings.splice(0..0, index_warnings);
    report.parsed.files += index_parsed.files;
    report.parsed.bytes += index_parsed.bytes;
    let prune_started = Instant::now();
    // The prune floor/mark rows are not derived from the transcripts: commit them at `FULL` like
    // `open`, then return to `NORMAL` for the derived index merge below.
    with_full_durability(&db, || {
        tool_prune::prune(&db, settings.tool_row_retention_days, tool_cutoff)
            .context("prune the tool rows")
    })?;
    report.phases.tool_prune = prune_started.elapsed().as_millis() as u64;
    let merge_started = Instant::now();
    fts_merge::merge_if_due(&db, settings.fts_merge_hours, now_ms)
        .context("merge the full-text index")?;
    report.phases.fts_merge = merge_started.elapsed().as_millis() as u64;
    let vacuum_started = Instant::now();
    let store = env.settings.get::<SessionsSettings>();
    if store.incremental_vacuum {
        // Incremental vacuum rewrites pages of the database file rather than derived rows: `FULL`,
        // as `open` gives the reclaim caller.
        with_full_durability(&db, || {
            rollup::reclaim(&db, 1, store.vacuum_step_pages, false).context("return free archive pages")
        })?;
    }
    report.phases.vacuum = vacuum_started.elapsed().as_millis() as u64;
    // A write the ingest recorded from its typed error is also in the warnings this scan reads, and
    // `extend` carries no dedup: one lost write is one row, and the typed cause is the one kept.
    lost.retain(|row| !report.lost.iter().any(|kept| kept.write == row.write));
    report.lost.extend(lost);
    report.phases.metrics_catchup += phases.metrics_catchup;
    report.phases.lock_wait = phases.lock_wait;
    report.phases.lock_held = lock_acquired.elapsed().as_millis() as u64;
    let totals_started = Instant::now();
    let totals = totals(&db, None)?;
    report.phases.totals = totals_started.elapsed().as_millis() as u64;
    // After the last read: the helper leaves `db` with no busy wait.
    let wal_started = Instant::now();
    truncate_wal(&db);
    report.phases.wal_truncate = wal_started.elapsed().as_millis() as u64;
    // The judge calls take as long as the model does, so `frank sessions redact` and the next pass
    // must not wait on them.
    drop(pass_lock);
    // `truncate_wal` left `db` with no busy wait, and the judge steps write.
    db.busy_timeout(Duration::from_millis(settings.archive_busy_timeout_ms.min(i32::MAX as u64)))
        .context("restore the archive busy wait")?;
    let asks_started = Instant::now();
    let decision = env.settings.get::<DecisionSettings>();
    let judge = env.settings.get::<JudgeSettings>();
    let guarded_judge = |baseline: i64| -> anyhow::Result<Box<dyn frank_judge::Judge>> {
        let inner = (env.open_judge)()?;
        let busy_timeout_ms = u32::try_from(settings.archive_busy_timeout_ms).unwrap_or(u32::MAX);
        let conn = open_read_only_at(&path, busy_timeout_ms).context("open the archive for the redaction check")?;
        Ok(Box::new(RedactionGuardedJudge { inner, conn: std::sync::Mutex::new(conn), baseline }))
    };
    let judge_lock = judge_lock_path(&path);
    // The folder `frank status --asks` reads: an explicit sessionDir is its own folder, else the project's under the root.
    let folder = if root == env.agent_dir.join(env.sessions_dir_name) {
        let project = frank_rpc::project::project_root(env.cwd);
        frank_session::session::store::default_session_dir(&project.to_string_lossy(), &root)
    } else {
        root
    };
    let folder = folder.to_string_lossy();
    let mut ask_warnings = Vec::new();
    // Held across both steps, so two passes never judge the same asks.
    match frank_rpc::daemon::FileLock::try_exclusive(&judge_lock) {
        Ok(_judge_lock) => {
            // Which relayed messages repeat words of the chats, which `frank status --asks` reads; no model call.
            if let Err(error) = relay_links::fill(&db, now_ms) {
                ask_warnings.push(format!("relay links: {error:#}"));
            }
            // Each step's baseline is read before that step loads any text.
            match redaction_count(&db) {
                Ok(baseline) => ask_warnings.extend(asks::record(&db, decision, &folder, judge, &|| guarded_judge(baseline))),
                Err(error) => ask_warnings.push(format!("ask record: count the redacted messages: {error:#}")),
            }
            match redaction_count(&db) {
                Ok(baseline) => {
                    ask_warnings.extend(ask_outcomes::backfill_with(&db, decision, judge, || guarded_judge(baseline)));
                    // A reason quotes its reply; one collected before a redaction can be committed after it.
                    if !matches!(redaction_count(&db), Ok(count) if count == baseline)
                        && let Err(error) = db.execute(
                            "UPDATE user_asks SET outcome_reason = NULL \
                             WHERE outcome_reply IN (SELECT entry_id FROM redacted_message)",
                            [],
                        )
                    {
                        ask_warnings.push(format!("ask outcomes: clear the redacted reasons: {error:#}"));
                    }
                }
                Err(error) => ask_warnings.push(format!("ask outcomes: count the redacted messages: {error:#}")),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => ask_warnings.push(format!(
            "ask judging skipped: another pass holds {}; the next pass will judge them",
            judge_lock.display()
        )),
        Err(error) => ask_warnings.push(format!(
            "ask judging skipped: cannot lock {}: {error}",
            judge_lock.display()
        )),
    }
    report.warnings.splice(0..0, ask_warnings);
    report.phases.ask_records = asks_started.elapsed().as_millis() as u64;
    report.phases.index_open = phases.index_open;
    report.phases.archive_open = phases.archive_open;
    phases = report.phases;
    Ok(RunOutput {
        path,
        phases,
        report,
        totals,
        notes,
    })
}

/// Returns the archive's write-ahead log to zero bytes when no other connection is using it.
/// Leaves `db` with no busy wait, so a held reader or writer makes the checkpoint give up at once
/// instead of waiting while it holds the write lock.
pub fn truncate_wal(db: &Connection) {
    if db.busy_timeout(Duration::ZERO).is_ok() {
        index::drain_wal(db);
    }
}

/// The `archived_file.mtime_ms` a lane file holds until a pass commits its lane row, so a later pass
/// takes it as changed: only a pass writes a lane's `lane_runs` row and tool rows.
const PASS_PENDING_MTIME_MS: i64 = -1;

/// Archives just this one session file's new entries into `session_messages`, for the one file a
/// finished reply needs. It writes the message rows and checkpoint offset a pass writes, and no lane
/// row, so a lane file stays not current (`PASS_PENDING_MTIME_MS`).
pub fn archive_one(
    conn: &Connection,
    path: &Path,
    agent_dir: &Path,
    settings: &frank_settings::Settings,
) -> anyhow::Result<usize> {
    let roles = archive_roles(settings);
    let roles: &[String] = &roles;
    let now_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let root = file_root(path)?;
    let mut report = Report::default();
    let candidate = match changed_file(conn, FRANK_SOURCE, &root, path.to_path_buf(), &mut report)?
    {
        Some(candidate) => candidate,
        None => return Ok(0),
    };
    let header = match session_header(path)? {
        Some(header) => header,
        None => return Ok(0),
    };
    // Only a flat childComposition header can name its lane from the roster; no other header needs the map.
    let named = if header.lane.is_none() && header.child_composition.is_some() {
        header_naming_lane(&header, path, &lane_by_path(agent_dir, settings))
    } else {
        None
    };
    archive_file(
        conn,
        &candidate,
        named.as_ref().unwrap_or(&header),
        roles,
        now_ms,
        &mut Pending::new(),
        &mut report,
    )?;
    Ok(report.messages_added)
}

/// Frank's own root first, then `sessionSearch.roots`, then the `--root` flags. A name that repeats
/// replaces its earlier entry in place, so the order stays the one the sources were named in.
fn sources(
    settings: &frank_settings::Settings,
    own_root: &Path,
    flags: &[String],
    own_root_only: bool,
) -> anyhow::Result<Vec<SourceRoot>> {
    let settings = settings.get::<SessionSearchSettings>();
    let mut sources = Vec::new();
    put_source(&mut sources, FRANK_SOURCE, own_root.to_path_buf());
    if !own_root_only {
        for (name, root) in &settings.roots {
            put_source(&mut sources, name, PathBuf::from(root));
        }
    }
    for flag in flags {
        let (name, root) = flag
            .split_once('=')
            .filter(|(name, _)| !name.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--root expects NAME=PATH, got `{flag}`"))?;
        put_source(&mut sources, name, PathBuf::from(root));
    }
    Ok(sources)
}

/// The roles this run writes: the `--roles` flag when set, else `sessionSearch.archiveRoles`.
fn roles(settings: &frank_settings::Settings, flag: Option<&str>) -> anyhow::Result<Vec<String>> {
    let Some(flag) = flag else {
        return Ok(default_roles(settings));
    };
    flag.split(',')
        .map(|token| {
            let token = token.trim();
            if token.is_empty() {
                bail!("--roles expects comma-separated role names, got `{flag}`");
            }
            Ok(token.to_owned())
        })
        .collect()
}

fn put_source(sources: &mut Vec<SourceRoot>, name: &str, root: PathBuf) {
    match sources.iter_mut().find(|source| source.name == name) {
        Some(source) => source.root = root,
        None => sources.push(SourceRoot {
            name: name.to_owned(),
            root,
        }),
    }
}
