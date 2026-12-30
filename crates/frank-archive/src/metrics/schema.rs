//! The index shape, from CmpMetricsDb 4.4: five journal tables over the session files, where
//! `ingest` also holds the meta row, and two quota tables over the account usage endpoint. The
//! program tables are the session archive's, not this index's.

use std::thread;
use std::time::Instant;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::copies;
use super::refusal::{aborted_condition, is_refusal};

/// Old error rows `fill_refused` or `mark_aborted` updates per transaction.
const REFUSED_BATCH_ROWS: i64 = 2000;

pub const SCHEMA_VERSION: i64 = 1;
/// Bumped when the fold's content changes, so an index written by an older build is re-ingested.
// Revision 7: compaction `event` rows now carry `tokens_after`, so unchanged files must
// re-ingest whole (`ingest_session` compares this revision, and `ingest_appended` refuses a
// stale one) to backfill rows written with NULL.
// Revision 8: call rows carry `turn_id`, the 1-based turn of the user or custom message before them
// in their session, and the checkpoint carries `user_turns`, the running count, so unchanged files
// must re-ingest whole to backfill `turn_id` on rows written with NULL.
// Revision 9: a copied call row is matched to its origin by the call's provider, model, attempt and
// timing, not by entry id, so unchanged files must re-ingest whole to drop copies counted twice.
pub const STRUCTURE_REVISION: i64 = 9;

const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS call (
  session_id TEXT NOT NULL, entry_id TEXT NOT NULL, parent_id TEXT, ts_ms INTEGER NOT NULL, lane TEXT,
  purpose TEXT NOT NULL, provider TEXT NOT NULL, api TEXT NOT NULL, account TEXT,
  model_requested TEXT NOT NULL, model_served TEXT, chain TEXT, hop INTEGER, attempt INTEGER NOT NULL,
  input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER,
  cache_write_1h_tokens INTEGER, reasoning_tokens INTEGER, total_tokens INTEGER,
  cost_nano INTEGER, cost_source TEXT NOT NULL, outcome TEXT NOT NULL,
  http_status INTEGER, rate_limit TEXT, error_class TEXT, stop_reason TEXT,
  request_start_ms INTEGER, first_token_ms INTEGER, first_output_ms INTEGER, done_ms INTEGER,
  context_used INTEGER, context_limit INTEGER, prompt_fingerprint TEXT,
  copied INTEGER NOT NULL DEFAULT 0,
  "trigger" TEXT,
  PRIMARY KEY (session_id, entry_id)
);
CREATE INDEX IF NOT EXISTS call_session ON call (session_id);
CREATE INDEX IF NOT EXISTS call_entry ON call (entry_id);
CREATE INDEX IF NOT EXISTS call_request ON call (request_start_ms);
CREATE INDEX IF NOT EXISTS call_provider_model ON call (provider, model_served);
CREATE INDEX IF NOT EXISTS call_account ON call (account, ts_ms, cost_nano);
CREATE INDEX IF NOT EXISTS call_outcome_ts ON call (outcome, ts_ms);

-- The sections of the rendered system prompt a session froze, keyed by the prompt fingerprint, so a
-- cache miss names the block that changed. Written from the session's system_prompt entries.
CREATE TABLE IF NOT EXISTS prompt_block (
  fingerprint TEXT NOT NULL, block TEXT NOT NULL, sha TEXT NOT NULL, bytes INTEGER NOT NULL,
  PRIMARY KEY (fingerprint, block)
);

CREATE TABLE IF NOT EXISTS tool_call (
  session_id TEXT NOT NULL, entry_id TEXT NOT NULL, tool_call_id TEXT NOT NULL, name TEXT NOT NULL,
  started_ms INTEGER, duration_ms INTEGER, is_error INTEGER, args_bytes INTEGER, result_bytes INTEGER,
  child_session_id TEXT, command_class TEXT, error_text TEXT, refused INTEGER,
  PRIMARY KEY (session_id, entry_id, tool_call_id)
);

CREATE TABLE IF NOT EXISTS event (
  session_id TEXT NOT NULL, entry_id TEXT NOT NULL, kind TEXT NOT NULL,
  tokens_before INTEGER, tokens_after INTEGER, model TEXT,
  PRIMARY KEY (session_id, entry_id)
);
-- The argument size of each tool call whose result is not indexed yet, so the result's pass can write
-- its `tool_call` row without the call's entry. A row goes when its result lands.
CREATE TABLE IF NOT EXISTS pending_call (
  session_id TEXT NOT NULL, tool_call_id TEXT NOT NULL, args_bytes INTEGER NOT NULL,
  command_class TEXT,
  PRIMARY KEY (session_id, tool_call_id)
);

-- A primary key treats NULLs as distinct, so the dimension keys default to '' to make the
-- unknown bucket one row instead of one per insert.
CREATE TABLE IF NOT EXISTS rollup (
  structure_revision INTEGER NOT NULL, bucket_ms INTEGER NOT NULL,
  provider TEXT NOT NULL, model_served TEXT NOT NULL DEFAULT '', account TEXT NOT NULL DEFAULT '',
  lane TEXT NOT NULL DEFAULT '', outcome TEXT NOT NULL, cost_source TEXT NOT NULL,
  calls INTEGER NOT NULL DEFAULT 0, ok INTEGER, failed INTEGER, unknown_input INTEGER,
  unknown_cost INTEGER, unknown_output INTEGER, unknown_cache_read INTEGER,
  unknown_cache_write INTEGER, unknown_reasoning INTEGER, zero_token_calls INTEGER,
  input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER,
  cache_write_1h_tokens INTEGER, reasoning_tokens INTEGER, total_tokens INTEGER, cost_nano INTEGER,
  latency_sum_ms INTEGER, latency_n INTEGER, ttft_sum_ms INTEGER, ttft_n INTEGER,
  tps_sum INTEGER, tps_n INTEGER, timed_output_tokens INTEGER, timed_latency_ms INTEGER,
  first_ts INTEGER, last_ts INTEGER,
  PRIMARY KEY (structure_revision, bucket_ms, provider, model_served, account, lane, outcome, cost_source)
);

-- The meta row lives here (session_id ''), not in a table of its own.
CREATE TABLE IF NOT EXISTS ingest (
  session_id TEXT NOT NULL PRIMARY KEY,
  file_size INTEGER, last_entry_id TEXT, ingested_at_ms INTEGER,
  schema_version INTEGER, structure_revision INTEGER
);

-- The header id of each session file the last walk saw, so a later process opens a file for its
-- header only when its size or mtime changed.
CREATE TABLE IF NOT EXISTS session_walk (
  path TEXT NOT NULL PRIMARY KEY, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL,
  session_id TEXT NOT NULL
);

-- A subscription usage window of one account, and each poll's reading of it. availability is
-- 'active' when the endpoint reports it and no non-expired window of the account is at 100% used or
-- more, 'exhausted' when the endpoint reports it and one is (a window past cycle_end_ms counts as
-- reset), and 'inactive' once the endpoint stops reporting it; snapshots keep every reading by time.
CREATE TABLE IF NOT EXISTS account_quota_windows (
  account_key TEXT NOT NULL, provider TEXT NOT NULL, provider_window_id TEXT NOT NULL,
  availability TEXT NOT NULL,
  PRIMARY KEY (account_key, provider, provider_window_id)
);
CREATE TABLE IF NOT EXISTS account_quota_snapshots (
  account_key TEXT NOT NULL, provider TEXT NOT NULL, provider_window_id TEXT NOT NULL,
  observed_at_ms INTEGER NOT NULL, cycle_end_ms INTEGER, used_percent REAL NOT NULL,
  PRIMARY KEY (account_key, provider, provider_window_id, observed_at_ms)
);
CREATE TABLE IF NOT EXISTS account_balance_readings (
  account_key TEXT NOT NULL, provider TEXT NOT NULL, observed_at_ms INTEGER NOT NULL,
  remaining REAL NOT NULL, unit TEXT NOT NULL,
  PRIMARY KEY (account_key, observed_at_ms)
);

-- Agent spend, which the call rows already hold: one row per lane, the unknown lane under ''.
CREATE VIEW IF NOT EXISTS spend AS
  SELECT COALESCE(lane, '') AS lane, COUNT(*) AS calls,
    SUM(total_tokens) AS tokens, SUM(cost_nano) AS cost_nano,
    SUM(cost_nano IS NULL) AS unknown_cost,
    MIN(ts_ms) AS first_ts, MAX(ts_ms) AS last_ts
  FROM call GROUP BY COALESCE(lane, '');
"#;

pub fn apply(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(DDL)?;
    // Not a table a rebuild drops, so a replaced index keeps the prune cutoff.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS retention (
           id INTEGER PRIMARY KEY CHECK (id = 1),
           cutoff_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS relay_merge (
           id INTEGER PRIMARY KEY CHECK (id = 1),
           next_rowid INTEGER NOT NULL,
           end_rowid INTEGER NOT NULL
         );
         CREATE TRIGGER IF NOT EXISTS relay_merge_reuse AFTER DELETE ON call
         WHEN OLD.rowid > (SELECT COALESCE(MAX(rowid), 0) FROM call)
         BEGIN
           UPDATE relay_merge SET
             next_rowid = MIN(next_rowid, (SELECT COALESCE(MAX(rowid), 0) FROM call)),
             end_rowid = MIN(end_rowid, (SELECT COALESCE(MAX(rowid), 0) FROM call));
         END;",
    )?;
    // The session archive owns the program tables now. An index an older build wrote keeps its
    // copies until this drops them.
    conn.execute_batch(
        "DROP TABLE IF EXISTS unit; DROP TABLE IF EXISTS verdict; DROP TABLE IF EXISTS build; \
         DROP TABLE IF EXISTS landing;",
    )?;
    add_prompt_fingerprint(conn)?;
    // After the column exists: an index file written before it has no prompt_fingerprint yet. The
    // prune's prompt_block test is a correlated lookup by this column; without it each prompt_block
    // row scans every call.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS call_prompt_fingerprint ON call (prompt_fingerprint);",
    )?;
    add_role(conn)?;
    add_trigger(conn)?;
    add_machine(conn)?;
    // The panel's token read is one ts_ms range over eight columns; a covering index serves it in
    // one search with no sort. Building that wide index over the whole `call` table on an open
    // would hold up the first read on a production-size database, so the open path builds only the
    // narrow `call_ts` index that serves the ts_ms range until `ensure_wide_index` builds the wide
    // index on the writer thread and drops `call_ts` there (create before drop, preserved in that
    // background fn). Once the wide index exists this open drops `call_ts` and builds nothing.
    // Mixed rollout: an older build still creates the wide index and drops `call_ts` on its own
    // open, so the two builds can each rebuild once per open until every binary is upgraded.
    if index_exists(conn, "call_ts_tokens")? {
        conn.execute_batch("DROP INDEX IF EXISTS call_ts;")?;
    } else {
        conn.execute_batch("CREATE INDEX IF NOT EXISTS call_ts ON call (ts_ms);")?;
    }
    add_copied(conn)?;
    // After the column exists. `request_failures` seeks each provider's newest request sent with no
    // account through it; without it that read walks every such row.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS call_keyless ON call (provider, ts_ms) \
         WHERE account IS NULL AND copied = 0 AND outcome IN ('ok','error');",
    )?;
    add_first_output_ms(conn)?;
    add_rate_limit(conn)?;
    add_timing_columns(conn)?;
    add_ingest_offset(conn)?;
    add_command_class(conn)?;
    add_error_text(conn)?;
    add_refused(conn)?;
    add_turn_id(conn)?;
    add_user_turns(conn)?;
    add_billed(conn)?;
    // A reader's open must not wait for the write lock: a stamp already current is not rewritten.
    let stamped: Option<(Option<i64>, Option<i64>)> = conn
        .query_row(
            "SELECT schema_version, structure_revision FROM ingest WHERE session_id = ''",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if stamped == Some((Some(SCHEMA_VERSION), Some(STRUCTURE_REVISION))) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO ingest (session_id, schema_version, structure_revision) VALUES ('', ?1, ?2) \
         ON CONFLICT(session_id) DO UPDATE SET schema_version=excluded.schema_version, \
         structure_revision=excluded.structure_revision",
        params![SCHEMA_VERSION, STRUCTURE_REVISION],
    )?;
    Ok(())
}

/// Whether an index named `name` exists in the schema.
pub(crate) fn index_exists(conn: &Connection, name: &str) -> anyhow::Result<bool> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
        [name],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    Ok(present)
}

/// Builds the wide covering index for the panel's token read and drops the narrow `call_ts` it
/// replaces. CREATE runs before DROP so a ts_ms index always exists, and both statements are
/// idempotent, so a retry after a crash between them converges. Runs on the writer thread, off the
/// open path, so a production-size `call` table does not hold up the first read. It then widens a
/// narrow `call_account` (see `widen_call_account_index`). Last it reclassifies the stored rows of
/// aborted calls (see `mark_aborted`), classifies the error rows that have no `refused` value yet
/// (see `fill_refused`) and merges the relayed rows that stand beside their journal rows (see
/// `copies::merge_relayed`).
pub fn ensure_wide_index(conn: &Connection) -> anyhow::Result<()> {
    // The account-use header read looks for the rare `anthropic-ratelimit-unified` headers: the
    // partial index holds only those rows, and the query's WHERE literal must stay text-for-text
    // identical to its WHERE term. Built here (writer thread), not in `apply()`/DDL, so a
    // production-size `call` table does not build it on the open path.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS call_ts_tokens ON call (ts_ms, provider, model_served,\n         model_requested, role, lane, input_tokens, output_tokens, cache_read_tokens,\n         cache_write_tokens, reasoning_tokens, cost_nano);\n         DROP INDEX IF EXISTS call_ts;\n         CREATE INDEX IF NOT EXISTS call_rate_limit ON call (ts_ms) WHERE rate_limit LIKE '%ratelimit-unified%';",
    )?;
    // The error-window read (`started_ms` bounds with `is_error = 1`) walked every error row: the
    // only error index is keyed on `error_text`. This partial index holds just the error rows, about
    // 3.8% of `tool_call`, so the window visits only its own rows.
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS tool_call_error_started ON tool_call (started_ms) WHERE is_error = 1;",
    )?;
    widen_call_account_index(conn)?;
    mark_aborted(conn)?;
    fill_refused(conn)?;
    copies::merge_relayed(conn)
}

/// Rebuilds a `call_account` on `(account)` alone as `(account, ts_ms, cost_nano)` under the same
/// name, so an older build's `CREATE INDEX IF NOT EXISTS` does not rebuild the narrow one. Drop and
/// create share one transaction, so no reader sees the table without an account index. The table is
/// read first, holding no write lock: measured on 3.6M rows / 8.4 GB, building cold held the write
/// lock 28-41 s, past the writer's 35 s busy timeout; after the read it was held 3-5 s.
fn widen_call_account_index(conn: &Connection) -> anyhow::Result<()> {
    if call_account_is_wide(conn)? {
        return Ok(());
    }
    conn.query_row(
        "SELECT count(account), total(ts_ms), total(cost_nano) FROM call NOT INDEXED",
        [],
        |_| Ok(()),
    )?;
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Another process may have rebuilt it since the first check.
    if !call_account_is_wide(&transaction)? {
        transaction.execute_batch(
            "DROP INDEX IF EXISTS call_account;
             CREATE INDEX call_account ON call (account, ts_ms, cost_nano);",
        )?;
    }
    transaction.commit()?;
    Ok(())
}

fn call_account_is_wide(conn: &Connection) -> anyhow::Result<bool> {
    let wide: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_index_info('call_account') WHERE name = 'ts_ms'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count == 1),
    )?;
    Ok(wide)
}

fn add_timing_columns(conn: &Connection) -> anyhow::Result<()> {
    let columns = [
        (
            "ttft_ms",
            "INTEGER",
            "CASE WHEN first_token_ms >= request_start_ms THEN first_token_ms - request_start_ms END",
        ),
        (
            "prefill_tps",
            "REAL",
            "CASE WHEN first_token_ms > request_start_ms AND input_tokens IS NOT NULL THEN input_tokens * 1000.0 / (first_token_ms - request_start_ms) END",
        ),
        (
            "decode_ms",
            "INTEGER",
            "CASE WHEN done_ms >= COALESCE(first_output_ms, first_token_ms) THEN done_ms - COALESCE(first_output_ms, first_token_ms) END",
        ),
        (
            "decode_tps",
            "REAL",
            "CASE WHEN done_ms > COALESCE(first_output_ms, first_token_ms) AND output_tokens IS NOT NULL THEN output_tokens * 1000.0 / (done_ms - COALESCE(first_output_ms, first_token_ms)) END",
        ),
        (
            "wall_ms",
            "INTEGER",
            "CASE WHEN done_ms >= request_start_ms THEN done_ms - request_start_ms END",
        ),
    ];
    drop_column(conn, "prefill_ms")?;
    if decode_over_first_token(conn)? {
        // The decode columns were generated over first_token_ms; re-add them over first_output_ms.
        drop_column(conn, "decode_ms")?;
        drop_column(conn, "decode_tps")?;
    }
    for (name, kind, expression) in columns {
        let present: bool = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_xinfo('call') WHERE name = ?1",
            [name],
            |row| row.get::<_, i64>(0).map(|count| count > 0),
        )?;
        if !present {
            let sql = format!(
                "ALTER TABLE call ADD COLUMN {name} {kind} GENERATED ALWAYS AS ({expression}) VIRTUAL"
            );
            match conn.execute_batch(&sql) {
                Ok(()) => {}
                Err(err) if duplicate_column(&err) => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(())
}

/// Whether the stored `call` definition still generates decode over `first_token_ms` alone. It reads
/// the table definition, which SQLite keeps verbatim, so an interrupted rebuild is finished by the
/// next open.
fn decode_over_first_token(conn: &Connection) -> anyhow::Result<bool> {
    let table: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'call'",
        [],
        |row| row.get(0),
    )?;
    Ok(!table.contains("COALESCE(first_output_ms, first_token_ms)"))
}

/// Adds `first_output_ms` to an index written before it existed.
fn add_first_output_ms(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'first_output_ms'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE call ADD COLUMN first_output_ms INTEGER;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Adds `rate_limit` to an index written before it existed. Old calls keep NULL: they have no headers.
fn add_rate_limit(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'rate_limit'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE call ADD COLUMN rate_limit TEXT;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn drop_column(conn: &Connection, name: &str) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_xinfo('call') WHERE name = ?1",
        [name],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        conn.execute_batch(&format!("ALTER TABLE call DROP COLUMN {name}"))?;
    }
    Ok(())
}

fn add_prompt_fingerprint(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'prompt_fingerprint'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE call ADD COLUMN prompt_fingerprint TEXT;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The turn a call belongs to: the 1-based index of the user or custom message before it in its session.
/// Calls written before turns were stored keep NULL until the re-ingest at the current revision.
fn add_turn_id(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'turn_id'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE call ADD COLUMN turn_id INTEGER;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The number of user and custom messages a session file held up to its checkpoint offset, so an
/// appended pass numbers its calls' turns from where the last pass stopped. An index written before the
/// column starts at 0; its files re-ingest whole at the current revision.
fn add_user_turns(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('ingest') WHERE name = 'user_turns'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE ingest ADD COLUMN user_turns INTEGER NOT NULL DEFAULT 0;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Marks the copies of another session's call. Calls written before copies were stored are origins, so
/// they keep the default 0.
fn add_copied(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'copied'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE call ADD COLUMN copied INTEGER NOT NULL DEFAULT 0;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The machine that made a relayed call, named by the key holder's relay listener; NULL for a call
/// this machine made itself. Rows written before relaying was recorded keep NULL; no backfill.
fn add_machine(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'machine'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE call ADD COLUMN machine TEXT;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The seat a call was recorded under. Calls written before roles were stored keep NULL; no backfill.
fn add_role(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'role'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE call ADD COLUMN role TEXT;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// What started the lane a call ran in. Rows written before the column, and calls of a session whose
/// header names no trigger, keep NULL; nothing fills old rows because one write transaction over
/// 3.24M rows held the lock for 31 s.
fn add_trigger(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'trigger'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE call ADD COLUMN \"trigger\" TEXT;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Whether a call was billed in cash (`1`), on a plan or locally (`0`), or unknown (`NULL`).
/// Calls written before billing basis was recorded keep NULL; nothing backfills them.
fn add_billed(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('call') WHERE name = 'billed'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch(
        "ALTER TABLE call ADD COLUMN billed INTEGER CHECK (billed IN (0, 1) OR billed IS NULL);",
    ) {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The byte offset a session file's last whole parse ended at, with the head and tail hashes over
/// it, so the next ingest parses only what was appended past it. NULL means no offset: the next
/// ingest is a whole parse.
fn add_ingest_offset(conn: &Connection) -> anyhow::Result<()> {
    for (name, kind) in [
        ("parsed_bytes", "INTEGER"),
        ("head_hash", "TEXT"),
        ("tail_hash", "TEXT"),
    ] {
        let present: bool = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('ingest') WHERE name = ?1",
            [name],
            |row| row.get::<_, i64>(0).map(|count| count > 0),
        )?;
        if present {
            continue;
        }
        match conn.execute_batch(&format!("ALTER TABLE ingest ADD COLUMN {name} {kind};")) {
            Ok(()) => {}
            Err(err) if duplicate_column(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// The command class of a bash call, on its `tool_call` row and on its `pending_call` row until the
/// result lands. An index written before the column gains it here; its older rows keep no class.
fn add_command_class(conn: &Connection) -> anyhow::Result<()> {
    for table in ["tool_call", "pending_call"] {
        let present: bool = conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = 'command_class'"
            ),
            [],
            |row| row.get::<_, i64>(0).map(|count| count > 0),
        )?;
        if present {
            continue;
        }
        match conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN command_class TEXT;"
        )) {
            Ok(()) => {}
            Err(err) if duplicate_column(&err) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// The first line of a failed tool call's result, on its `tool_call` row. An index written before the
/// column gains it here; its older rows keep NULL.
fn add_error_text(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('tool_call') WHERE name = 'error_text'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE tool_call ADD COLUMN error_text TEXT;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Whether Frank refused an errored tool call on purpose: 1 refused, 0 failed. NULL is a call that
/// succeeded or was aborted, an error row with no recorded text, a row an older build wrote, or an old row
/// `fill_refused` has not reached. An index written before the column gains it here, empty.
fn add_refused(conn: &Connection) -> anyhow::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('tool_call') WHERE name = 'refused'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if present {
        return Ok(());
    }
    match conn.execute_batch("ALTER TABLE tool_call ADD COLUMN refused INTEGER;") {
        Ok(()) => Ok(()),
        Err(err) if duplicate_column(&err) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Sets `refused` on the error rows that have none, from their stored text, so an upgraded index reads
/// right with no re-ingest. It runs off the open path in short batches: filling in one transaction on
/// the open held the write lock for nearly all of a 31 s open (3.24M rows / 175k error rows), while
/// other processes wait only `metrics.busyTimeoutMs` (5000). Rows are classified with no write lock
/// held, and after each transaction it sleeps as long as that one took, so a waiting process gets the
/// lock. The partial index is empty once the fill is done, so later runs cost nothing; it also finds
/// rows an older build writes later. A crash leaves the rest NULL for the next run.
fn fill_refused(conn: &Connection) -> anyhow::Result<()> {
    if !index_exists(conn, "tool_call_unclassified")? {
        // Read the table first, holding no write lock, as `widen_call_account_index` does.
        conn.query_row(
            "SELECT count(is_error), count(error_text), count(refused) FROM tool_call NOT INDEXED",
            [],
            |_| Ok(()),
        )?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS tool_call_unclassified ON tool_call (is_error) \
             WHERE is_error = 1 AND error_text IS NOT NULL AND error_text <> '' AND refused IS NULL;",
        )?;
    }
    let mut read = conn.prepare(
        "SELECT rowid, name, error_text, duration_ms FROM tool_call INDEXED BY tool_call_unclassified \
         WHERE is_error = 1 AND error_text IS NOT NULL AND error_text <> '' AND refused IS NULL LIMIT ?1",
    )?;
    loop {
        let batch: Vec<(i64, String, String, bool)> = read
            .query_map([REFUSED_BATCH_ROWS], |row| {
                let name: String = row.get(1)?;
                let line: String = row.get(2)?;
                let ran = row.get::<_, Option<i64>>(3)?.is_some();
                let refused = is_refusal(&name, &line, ran, None);
                Ok((row.get(0)?, name, line, refused))
            })?
            .collect::<rusqlite::Result<_>>()?;
        if batch.is_empty() {
            return Ok(());
        }
        let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let locked = Instant::now();
        let mut updated = 0;
        {
            // Name and text too: a row replaced since the read may have reused its rowid.
            let mut mark = transaction.prepare(
                "UPDATE tool_call SET refused = ?1 \
                 WHERE rowid = ?2 AND refused IS NULL AND name = ?3 AND error_text = ?4",
            )?;
            for (rowid, name, line, refused) in &batch {
                updated += mark.execute(params![refused, rowid, name, line])?;
            }
        }
        transaction.commit()?;
        // Nothing moved, so the same rows would be read again; leave them for the next process.
        if updated == 0 {
            return Ok(());
        }
        thread::sleep(locked.elapsed());
    }
}

/// Sets `is_error` and `refused` to NULL on the stored error rows of aborted calls, as ingest writes
/// them, in the same short batches as `fill_refused`. The partial index finds rows an older build
/// writes later, and holds no listed text once they are marked.
fn mark_aborted(conn: &Connection) -> anyhow::Result<()> {
    if !index_exists(conn, "tool_call_error_text")? {
        // Read the table first, holding no write lock, as `widen_call_account_index` does.
        conn.query_row(
            "SELECT count(is_error), count(error_text) FROM tool_call NOT INDEXED",
            [],
            |_| Ok(()),
        )?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS tool_call_error_text ON tool_call (error_text) \
             WHERE is_error = 1;",
        )?;
    }
    let rows = format!(
        "SELECT rowid FROM tool_call INDEXED BY tool_call_error_text WHERE is_error = 1 AND {}",
        aborted_condition()
    );
    // A read first: an UPDATE that matches nothing still takes the write lock.
    let mut any = conn.prepare(&format!("SELECT EXISTS({rows})"))?;
    let mut mark = conn.prepare(&format!(
        "UPDATE tool_call SET is_error = NULL, refused = NULL WHERE rowid IN ({rows} LIMIT ?1)"
    ))?;
    while any.query_row([], |row| row.get::<_, bool>(0))? {
        let started = Instant::now();
        mark.execute([REFUSED_BATCH_ROWS])?;
        thread::sleep(started.elapsed());
    }
    Ok(())
}

fn duplicate_column(err: &rusqlite::Error) -> bool {
    err.to_string().contains("duplicate column name")
}
