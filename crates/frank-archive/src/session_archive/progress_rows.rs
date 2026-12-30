//! The `lane_runs` rows `frank status`'s progress section reads: one row per lane run, newest
//! facts included. Read-only, beside `tracked_asks`: the diagnostics crate has no rusqlite
//! dependency of its own, so the rows reach it through this query and no schema changes.
//! A column an older archive does not carry yet (the settle facts `lane_facts` adds) reads as
//! NULL, so a minimal or older database still answers with the columns it has. Rows stream to
//! a callback in run order, borrowed from the statement, so the archive is never held as a list.

use rusqlite::types::ValueRef;
use rusqlite::{Connection, Row};
use std::collections::{HashMap, HashSet};

/// One `lane_runs` row, borrowed from the statement's current row. `None` is a NULL column or a
/// column the archive does not have.
#[derive(Debug, Clone, Copy)]
pub struct ProgressRow<'a> {
    pub lane: &'a str,
    pub parent: Option<&'a str>,
    pub label: Option<&'a str>,
    pub unit: Option<&'a str>,
    pub state: Option<&'a str>,
    pub source: &'a str,
    pub started_ms: Option<i64>,
    pub updated_at_ms: Option<i64>,
    pub ready_sha: Option<&'a str>,
    pub landed: bool,
    pub landed_sha: Option<&'a str>,
    pub landed_at_ms: Option<i64>,
    pub head: Option<&'a str>,
    pub gate_status: Option<&'a str>,
    pub gated_sha: Option<&'a str>,
    pub land_status: Option<&'a str>,
    pub report_routine: bool,
    pub report_blocked: bool,
}

/// One installed-behavior observation recorded on a lane: a verifier verdict row.
/// `pass` is `Some(1)` PASS, `Some(0)` FAIL, `None` a verdict that said neither.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BehaviorCheck {
    /// The lane that ran the check (the verdict row's lane); the verifier lane for a
    /// parent-attached check, this lane for a direct one.
    pub lane: String,
    pub pass: Option<i64>,
    pub sha: Option<String>,
}

/// The columns read, in select order; a column missing from the table selects NULL in its place.
const COLUMNS: [&str; 18] = [
    "lane",
    "parent",
    "label",
    "unit",
    "state",
    "source",
    "started_ms",
    "updated_at_ms",
    "ready_sha",
    "landed",
    "landed_sha",
    "landed_at_ms",
    "head",
    "gate_status",
    "gated_sha",
    "land_status",
    "report_routine",
    "report_blocked",
];

/// Calls `visit` once per `lane_runs` row, in run order: `started_ms`, then `updated_at_ms`, ties
/// in rowid order. Each row comes with the `verdict` rows attached to it. The order is served by
/// the `lane_runs_progress` index when the archive has it, and sorted otherwise.
pub fn for_each(
    conn: &Connection,
    mut visit: impl FnMut(&ProgressRow<'_>, &[BehaviorCheck]),
) -> anyhow::Result<()> {
    let mut present: HashSet<String> = HashSet::new();
    {
        let mut pragma = conn.prepare("PRAGMA table_info(lane_runs)")?;
        let names = pragma.query_map([], |row| row.get::<_, String>(1))?;
        for name in names {
            present.insert(name?);
        }
    }
    let column_or_null = |column: &'static str| -> &'static str {
        if present.contains(column) { column } else { "NULL" }
    };
    let select: Vec<&str> = COLUMNS.iter().copied().map(column_or_null).collect();
    let sql = format!(
        "SELECT {} FROM lane_runs ORDER BY {}, {}, rowid",
        select.join(", "),
        column_or_null("started_ms"),
        column_or_null("updated_at_ms"),
    );
    let checks = checks_by_lane(conn, present.contains("parent"))?;
    let no_checks: &[BehaviorCheck] = &[];
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let lane = text(row, 0)?.unwrap_or("");
        let attached = checks.get(lane).map_or(no_checks, Vec::as_slice);
        visit(
            &ProgressRow {
                lane,
                parent: text(row, 1)?,
                label: text(row, 2)?,
                unit: text(row, 3)?,
                state: text(row, 4)?,
                source: text(row, 5)?.unwrap_or(""),
                started_ms: row.get(6)?,
                updated_at_ms: row.get(7)?,
                ready_sha: text(row, 8)?,
                landed: row.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
                landed_sha: text(row, 10)?,
                landed_at_ms: row.get(11)?,
                head: text(row, 12)?,
                gate_status: text(row, 13)?,
                gated_sha: text(row, 14)?,
                land_status: text(row, 15)?,
                report_routine: row.get::<_, Option<i64>>(16)?.unwrap_or(0) != 0,
                report_blocked: row.get::<_, Option<i64>>(17)?.unwrap_or(0) != 0,
            },
            attached,
        );
    }
    Ok(())
}

/// A text column borrowed from the current row: `None` for NULL.
fn text<'r>(row: &'r Row<'_>, index: usize) -> rusqlite::Result<Option<&'r str>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        value => Ok(Some(value.as_str()?)),
    }
}

/// The `verdict` rows attached to each lane, oldest first (`ts`, then `sha`). A verifier lane's
/// verdict goes to its parent only, so one check counts once, against the lane it verified; any
/// other lane keeps the verdicts that name it. A self-parent attaches once. A missing `verdict`
/// table leaves every lane checkless.
fn checks_by_lane(
    conn: &Connection,
    has_parent: bool,
) -> anyhow::Result<HashMap<String, Vec<BehaviorCheck>>> {
    let verdicts: Vec<(String, Option<i64>, Option<String>)> = (|| -> anyhow::Result<_> {
        let mut statement = conn.prepare(
            "SELECT lane, pass, sha FROM verdict WHERE lane IS NOT NULL ORDER BY ts, sha",
        )?;
        let found = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
        })?;
        let mut all = Vec::new();
        for verdict in found {
            all.push(verdict?);
        }
        Ok(all)
    })()
    .unwrap_or_default();
    // The parent of each verdict's lane, for those lanes only: a lane with no parent row keeps its own.
    let mut parents: HashMap<String, String> = HashMap::new();
    if has_parent && !verdicts.is_empty() {
        let mut statement = conn.prepare(
            "SELECT COALESCE(lane, ''), parent FROM lane_runs \
             WHERE parent IS NOT NULL AND parent <> '' \
             AND lane IN (SELECT lane FROM verdict WHERE lane IS NOT NULL)",
        )?;
        let found = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for pair in found {
            let (lane, parent) = pair?;
            parents.insert(lane, parent);
        }
    }
    let mut by_lane: HashMap<String, Vec<BehaviorCheck>> = HashMap::new();
    for (lane, pass, sha) in verdicts {
        let target = parents.get(&lane).cloned().unwrap_or_else(|| lane.clone());
        by_lane.entry(target).or_default().push(BehaviorCheck {
            lane,
            pass,
            sha: sha.filter(|s| !s.is_empty()),
        });
    }
    Ok(by_lane)
}
