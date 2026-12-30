use rusqlite::types::ValueRef;
use rusqlite::{Connection, params};

use crate::metrics::quota_history;

use super::{
    BUCKET_MS, PAST, Plan, PruneReport, Walk, delete_past, file_bytes, incremental_vacuum,
    live_bytes, oldest_ts, plan_past, timed_write,
};

/// Brings a file over `max_db_bytes` down to it without wiping the index. The free pages come back first,
/// then the oldest UTC days go, one day at a time, while the live pages are over the cap; free pages do not
/// count, because the vacuum can always return them. Ledger rows (`delete_past` at a day cutoff) stop at the
/// newest max(`retention_days`, 1) days. A row dated after today does not move that floor: the newest day is
/// at most `today_ms`, so the cap never stores a cutoff in the future.
///
/// Every delete window and vacuum step commits on its own, so other writers get in between them, and nothing
/// can be rolled back. So before each day `can_free_a_page` reads the ledger rows the cap may still delete:
/// when they hold too little data to give a page back, none of them is deleted and the pass stops, because
/// days would be lost for nothing. That read is only an estimate (the rows may share pages with kept rows), so
/// each day's live pages are also counted after its delete and vacuum, and the pass stops at the first day
/// that freed none. report.cap_stop says why the pass stopped short.
///
/// A day is chosen, its rows measured and its delete windows found with plain reads, before any write lock.
pub(super) fn cap_to(
    conn: &Connection,
    max_db_bytes: u64,
    retention_days: u64,
    batch_rows: u64,
    today_ms: i64,
    walk: &mut Walk,
    report: &mut PruneReport,
) -> anyhow::Result<()> {
    incremental_vacuum(conn, batch_rows, walk)?;
    let newest: Option<i64> = conn.query_row("SELECT MAX(ts_ms) FROM call", [], |row| row.get(0))?;
    let Some(newest) = newest else {
        report.cap_stop = "no rows are left to prune".to_owned();
        report.file_bytes = file_bytes(conn)?;
        return Ok(());
    };
    let newest_day = (newest - newest.rem_euclid(BUCKET_MS)).min(today_ms);
    let keep_days = i64::try_from(retention_days.max(1))?;
    let ledger_floor = newest_day - (keep_days - 1) * BUCKET_MS;
    let batch = i64::try_from(batch_rows.max(1))?;
    // Tested before anything is planned, so a file already under the cap reads no rows.
    let mut live = live_bytes(conn)?;
    while live > max_db_bytes {
        let Some(oldest) = oldest_ts(conn)? else {
            report.cap_stop = "no rows are left to prune".to_owned();
            break;
        };
        if oldest - oldest.rem_euclid(BUCKET_MS) >= ledger_floor {
            report.cap_stop = "only the newest retention days are left".to_owned();
            break;
        }
        let day = match plan_oldest_day(conn, ledger_floor, batch)? {
            Some(day) if can_free_a_page(conn, ledger_floor, walk)? => day,
            _ => {
                report.cap_stop = "no day before the kept days frees a page to the freelist, so the file does not shrink".to_owned();
                break;
            }
        };
        delete_day(conn, &day, batch, walk, report)?;
        report.capped = true;
        incremental_vacuum(conn, batch_rows, walk)?;
        let left = live_bytes(conn)?;
        if left >= live {
            report.cap_stop =
                "the last day deleted freed no page, so the file does not shrink".to_owned();
            break;
        }
        live = left;
    }
    report.file_bytes = file_bytes(conn)?;
    Ok(())
}

/// The pages of data the ledger rows left to delete must hold before the cap takes another day. A run of rows
/// that long covers at least one whole page of its table.
const PAGES_TO_FREE_ONE: u64 = 2;

/// Whether the ledger rows the cap may still delete hold at least `PAGES_TO_FREE_ONE` pages of values: the rows
/// below `ledger_floor`. Quota snapshots stay once their copy failed, so they do not count then. It reads only
/// until they do.
fn can_free_a_page(conn: &Connection, ledger_floor: i64, walk: &Walk) -> anyhow::Result<bool> {
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let mut missing = u64::try_from(page_size)?.saturating_mul(PAGES_TO_FREE_ONE);
    for (table, condition, _) in PAST
        .iter()
        .filter(|(table, _, _)| *table != quota_history::TABLE || walk.quota_copy_stop.is_empty())
    {
        let mut statement = conn.prepare(&format!("SELECT * FROM {table} WHERE {condition}"))?;
        let columns = statement.column_count();
        let mut rows = statement.query(params![ledger_floor])?;
        while let Some(row) = rows.next()? {
            for column in 0..columns {
                let bytes = match row.get_ref(column)? {
                    ValueRef::Null => 0,
                    ValueRef::Integer(_) | ValueRef::Real(_) => 8,
                    ValueRef::Text(value) | ValueRef::Blob(value) => value.len(),
                };
                missing = missing.saturating_sub(u64::try_from(bytes)?);
            }
            if missing == 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Chooses the oldest UTC day and plans its delete, or returns None when none is left below `ledger_floor`,
/// the first of the kept days.
fn plan_oldest_day(conn: &Connection, ledger_floor: i64, batch: i64) -> anyhow::Result<Option<Plan>> {
    let Some(oldest) = oldest_ts(conn)? else {
        return Ok(None);
    };
    let day = oldest - oldest.rem_euclid(BUCKET_MS);
    if day >= ledger_floor {
        return Ok(None);
    }
    Ok(Some(plan_past(conn, day + BUCKET_MS, batch)?))
}

/// Deletes a planned day. The day's cutoff is stored before its rows go, so a run that stops part way cannot
/// let ingest add them back. Every day deleted advances `report.cap_cutoff_ms`, the printed cutoff, and the
/// stored one as well.
fn delete_day(
    conn: &Connection,
    day: &Plan,
    batch: i64,
    walk: &mut Walk,
    report: &mut PruneReport,
) -> anyhow::Result<()> {
    let cutoff = day.cutoff_ms;
    timed_write(conn, walk, || {
        conn.execute(
            "INSERT INTO retention (id, cutoff_ms) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET cutoff_ms = max(cutoff_ms, excluded.cutoff_ms)",
            params![cutoff],
        )?;
        Ok(())
    })?;
    report.ledger_cap_cutoff_ms = report.ledger_cap_cutoff_ms.max(cutoff);
    delete_past(conn, day, batch, walk, report)?;
    report.cap_cutoff_ms = report.cap_cutoff_ms.max(cutoff);
    Ok(())
}
