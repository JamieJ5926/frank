use anyhow::{Result, bail};
use frank_archive::metrics::{self, rollup};
use frank_session::session::entries::CallEntry;
use frank_types::{Call, Cost, CostSource, Outcome, Purpose, Usage, UsageCost};
use rusqlite::{Connection, params};

fn entry(id: &str, input: u64) -> CallEntry {
    CallEntry {
        id: id.to_owned(),
        parent_id: None,
        timestamp: "2026-01-01T00:00:00.000Z".to_owned(),
        call: Call {
            purpose: Purpose::Turn,
            provider: "provider".to_owned(),
            api: "api".to_owned(),
            model_requested: "model".to_owned(),
            model_served: Some("model".to_owned()),
            attempt: 0,
            usage: Usage {
                input: Some(input),
                output: Some(1),
                cache_read: Some(0),
                cache_write: Some(0),
                cache_write_1h: Some(0),
                reasoning: Some(0),
                total_tokens: Some(input + 1),
                cost: UsageCost::default(),
            },
            cost: Some(Cost(100)),
            cost_source: CostSource::Catalog,
            outcome: Outcome::Ok,
            ..Default::default()
        },
    }
}

/// One call row written straight by SQL, with no rollup update: the rollup is stale by
/// construction, so only a real generation check (which rebuilds) can make totals equal.
fn insert_call_row(conn: &Connection, entry_id: &str, input: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO call (session_id, entry_id, parent_id, ts_ms, lane, role, purpose, provider, api, account, model_requested, model_served, chain, hop, attempt, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cache_write_1h_tokens, reasoning_tokens, total_tokens, cost_nano, cost_source, outcome, http_status, rate_limit, error_class, stop_reason, request_start_ms, first_token_ms, first_output_ms, done_ms, context_used, context_limit, prompt_fingerprint, copied) VALUES ('session', ?1, NULL, 1767225600000, NULL, NULL, 'turn', 'provider', 'api', NULL, 'model', 'model', NULL, NULL, 0, ?2, 1, 0, 0, 0, 0, ?2 + 1, 100, 'catalog', 'ok', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0)",
        params![entry_id, input],
    )?;
    Ok(())
}

fn record(conn: &Connection, prefix: &str, count: u64) -> Result<()> {
    for i in 0..count {
        let call = entry(&format!("{prefix}-{i}"), 10 + i);
        metrics::ingest::record_call(conn, "session", None, None, &call)?;
    }
    Ok(())
}

/// (rollup calls, rollup cost, rollup input, rollup total tokens) at the current revision.
fn totals(conn: &Connection) -> Result<(i64, i64, i64, i64, i64)> {
    let revision = rollup::structure_revision();
    Ok(conn.query_row(
        "SELECT \
           (SELECT COALESCE(SUM(calls), 0) FROM rollup WHERE structure_revision = ?1), \
           (SELECT COALESCE(SUM(cost_nano), 0) FROM rollup WHERE structure_revision = ?1), \
           (SELECT COALESCE(SUM(input_tokens), 0) FROM rollup WHERE structure_revision = ?1), \
           (SELECT COALESCE(SUM(total_tokens), 0) FROM rollup WHERE structure_revision = ?1), \
           (SELECT COUNT(*) FROM call)",
        params![revision],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    )?)
}

/// The same sums read straight from the call rows the rollup is derived from.
fn call_totals(conn: &Connection) -> Result<(i64, i64, i64, i64)> {
    Ok(conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(cost_nano), 0), COALESCE(SUM(input_tokens), 0), \
                COALESCE(SUM(total_tokens), 0) FROM call",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?)
}

fn assert_totals_equal(conn: &Connection) -> Result<(i64, i64, i64, i64, i64)> {
    let rollup = totals(conn)?;
    let calls = call_totals(conn)?;
    if (rollup.0, rollup.1, rollup.2, rollup.3) != calls {
        bail!("rollup totals {rollup:?} != call totals {calls:?}");
    }
    Ok(rollup)
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let db1 = args.next().expect("db1 path argument");
    let db2 = args.next().expect("db2 path argument");
    let db3 = args.next().expect("db3 path argument");

    // 1. cold-open: a fresh database probes at least once.
    let conn = Connection::open(&db1)?;
    metrics::schema::apply(&conn)?;
    rollup::readiness::reset_generation_probes();
    rollup::ensure_generation(&conn)?;
    let probes = rollup::readiness::generation_probes();
    if probes < 1 {
        bail!("cold-open: expected probes >= 1, got {probes}");
    }
    println!("PASS cold-open probes={probes}");

    // 2. warm: 100 calls, zero further full probes, totals equal a rebuild from calls.
    // The cheap same-connection guard runs once per record_call (guard delta printed).
    let guard_before = rollup::readiness::guard_checks();
    record(&conn, "warm", 100)?;
    let delta = rollup::readiness::generation_probes() - probes;
    if delta != 0 {
        bail!("warm: expected probe delta 0 over 100 calls, got {delta}");
    }
    let guard_delta = rollup::readiness::guard_checks() - guard_before;
    if guard_delta == 0 {
        bail!("warm: expected guard_delta > 0 over 100 calls, got {guard_delta}");
    }
    println!("warm guard_checks_delta={guard_delta}");
    let totals = assert_totals_equal(&conn)?;
    if totals.0 != 100 {
        bail!("warm: expected 100 rollup calls, got {}", totals.0);
    }
    println!("PASS warm probes_delta=0 guard_delta={guard_delta} totals={totals:?}");

    // 3. reopen: totals still equal, and warm again after the first ensure.
    drop(conn);
    let conn = Connection::open(&db1)?;
    metrics::schema::apply(&conn)?;
    rollup::ensure_generation(&conn)?;
    let before = rollup::readiness::generation_probes();
    record(&conn, "reopen", 10)?;
    let delta = rollup::readiness::generation_probes() - before;
    if delta != 0 {
        bail!("reopen: expected warm probe delta 0, got {delta}");
    }
    let totals = assert_totals_equal(&conn)?;
    if totals.0 != 110 {
        bail!("reopen: expected 110 rollup calls, got {}", totals.0);
    }
    println!("PASS reopen probes_delta=0 totals={totals:?}");

    // 4. migration: a foreign DROP TABLE rollup must invalidate this connection's memo.
    {
        let other = Connection::open(&db1)?;
        other.execute("DROP TABLE rollup", [])?;
    }
    let before = rollup::readiness::generation_probes();
    rollup::ensure_generation(&conn)?;
    let delta = rollup::readiness::generation_probes() - before;
    if delta < 1 {
        bail!("migration: expected probe delta >= 1 after foreign DROP, got {delta}");
    }
    record(&conn, "migration", 5)?;
    let totals = assert_totals_equal(&conn)?;
    if totals.0 != 115 {
        bail!("migration: expected 115 rollup calls, got {}", totals.0);
    }
    println!("PASS migration probes_delta={delta} totals={totals:?}");

    // 5. second-database: a fresh path probes cold and counts only its own calls.
    let conn2 = Connection::open(&db2)?;
    metrics::schema::apply(&conn2)?;
    rollup::readiness::reset_generation_probes();
    rollup::ensure_generation(&conn2)?;
    let probes = rollup::readiness::generation_probes();
    if probes < 1 {
        bail!("second-database: expected probes >= 1, got {probes}");
    }
    record(&conn2, "db2", 3)?;
    let totals2 = assert_totals_equal(&conn2)?;
    if totals2.0 != 3 || totals2.0 == totals.0 {
        bail!("second-database: expected its own 3 calls, got {totals2:?} vs db1 {totals:?}");
    }
    println!("PASS second-database probes={probes} totals={totals2:?}");

    // 6. memory: readiness proven on one :memory: connection must not be inherited by a
    // second. The first proves current and closes; the second gets a direct-inserted call
    // row with no rollup update, so record_call must rebuild rather than trust a stale memo.
    {
        let mem = Connection::open_in_memory()?;
        metrics::schema::apply(&mem)?;
        rollup::ensure_generation(&mem)?;
        insert_call_row(&mem, "mem-first", 11)?;
        drop(mem);
        let mem2 = Connection::open_in_memory()?;
        metrics::schema::apply(&mem2)?;
        insert_call_row(&mem2, "mem-second", 22)?;
        record(&mem2, "mem", 2)?;
        let totals_mem = assert_totals_equal(&mem2)?;
        if totals_mem.0 != 3 {
            bail!("memory: expected 3 rollup calls (direct row plus 2 recorded), got {totals_mem:?}");
        }
        println!("PASS memory totals={totals_mem:?}");
    }

    // 7. legacy-columns: a generation_current-first read on a rollup that predates the
    // ADDED_COLUMNS must not mark the connection ready (it runs no migrate_columns).
    // ensure_generation afterwards migrates the table, and recorded calls then succeed
    // with totals equal to a rebuild from the call rows.
    {
        let conn3 = Connection::open(&db3)?;
        metrics::schema::apply(&conn3)?;
        conn3.execute("DROP TABLE rollup", [])?;
        // The legacy shape: every ADDED_COLUMNS column absent, and no call rows yet.
        conn3.execute_batch(
            "CREATE TABLE rollup (structure_revision INTEGER NOT NULL, bucket_ms INTEGER NOT NULL, provider TEXT NOT NULL, model_served TEXT NOT NULL DEFAULT '', account TEXT NOT NULL DEFAULT '', lane TEXT NOT NULL DEFAULT '', outcome TEXT NOT NULL, cost_source TEXT NOT NULL, calls INTEGER NOT NULL DEFAULT 0, ok INTEGER, failed INTEGER, unknown_input INTEGER, zero_token_calls INTEGER, input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER, cache_write_1h_tokens INTEGER, reasoning_tokens INTEGER, total_tokens INTEGER, cost_nano INTEGER, latency_sum_ms INTEGER, latency_n INTEGER, ttft_sum_ms INTEGER, ttft_n INTEGER, tps_sum INTEGER, tps_n INTEGER, first_ts INTEGER, last_ts INTEGER, PRIMARY KEY (structure_revision, bucket_ms, provider, model_served, account, lane, outcome, cost_source))",
        )?;
        let _ = rollup::snapshot_entry(&conn3, "session", "nobody")?;
        rollup::ensure_generation(&conn3)?;
        record(&conn3, "legacy", 2)?;
        let totals3 = assert_totals_equal(&conn3)?;
        if totals3.0 != 2 {
            bail!("legacy-columns: expected 2 rollup calls, got {totals3:?}");
        }
        println!("PASS legacy-columns totals={totals3:?}");
    }
    // 8. same-connection stale rollup: warm this connection (ensure + recorded calls so
    // the memo is primed), then DELETE FROM rollup on the SAME connection and record
    // more. Own-connection writes move neither schema_version nor data_version, so the
    // memo alone still reads ready; only a same-connection guard can catch this.
    {
        rollup::ensure_generation(&conn)?;
        record(&conn, "step8warm", 3)?;
        let _ = rollup::readiness::guard_checks();
        let warm_totals = assert_totals_equal(&conn)?;
        conn.execute("DELETE FROM rollup", [])?;
        record(&conn, "step8", 2)?;
        let totals8 = assert_totals_equal(&conn)?;
        if totals8.0 != warm_totals.0 + 2 {
            bail!("step8-delete: expected {} rollup calls, got {totals8:?}", warm_totals.0 + 2);
        }
        println!("PASS step8-delete totals={totals8:?}");
        // Variant: rollup table dropped on the same warm connection; the next
        // record_call must recover by recreating and rebuilding it.
        conn.execute("DROP TABLE rollup", [])?;
        record(&conn, "step8drop", 2)?;
        let totals8d = assert_totals_equal(&conn)?;
        if totals8d.0 != totals8.0 + 2 {
            bail!("step8-drop: expected {} rollup calls, got {totals8d:?}", totals8.0 + 2);
        }
        println!("PASS step8-drop totals={totals8d:?}");
    }
    // 9. mixed-revision: warm this connection, then on the SAME connection move one rollup
    // row to structure_revision cur-1 alongside the current-revision rows. A current row still
    // exists, so an equality-only guard would pass and skip the rebuild; the guard must match
    // generation_is_current's < / > / = seeks and force a rebuild, else totals diverge.
    {
        rollup::ensure_generation(&conn)?;
        record(&conn, "step9warm", 2)?;
        let warm_totals = assert_totals_equal(&conn)?;
        conn.execute(
            "UPDATE rollup SET structure_revision = ?1 WHERE rowid = (SELECT MIN(rowid) FROM rollup WHERE structure_revision = ?2)",
            params![rollup::structure_revision() - 1, rollup::structure_revision()],
        )?;
        record(&conn, "step9", 2)?;
        let totals9 = assert_totals_equal(&conn)?;
        if totals9.0 != warm_totals.0 + 2 {
            bail!("step9-mixed: expected {} rollup calls, got {totals9:?}", warm_totals.0 + 2);
        }
        println!("PASS step9-mixed totals={totals9:?}");
    }
    Ok(())
}
