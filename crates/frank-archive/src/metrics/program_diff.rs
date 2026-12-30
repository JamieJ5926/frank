//! The primary-key diff `metrics::program::import` writes inside its transaction: stores each
//! program table's rows, deletes ids absent from the desired rows and replaces only new or changed.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Transaction, params};

use super::program::{LandingRecord, UnitRecord, VerdictRecord};

/// Diffs `unit`, `verdict` and `landing` by primary key inside `tx`. Lane rows (`lane` set) are
/// written by `session_archive::backfill_lane_verdicts` and survive the import; the diff touches
/// only the ledger rows (`lane IS NULL`) and never a lane row.
pub(crate) fn diff_program_tables(
    tx: &Transaction,
    units: &[UnitRecord],
    verdicts: &[VerdictRecord],
    landings: &[LandingRecord],
) -> anyhow::Result<()> {
    // `unit`, keyed by id: delete ids absent from the desired rows, replace only new or changed.
    let mut stored: BTreeMap<String, (String, String, Option<String>, Option<String>, Option<String>)> =
        BTreeMap::new();
    {
        let mut statement = tx.prepare_cached("SELECT id, stack, state, sha, pr, branch FROM unit")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            stored.insert(row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?));
        }
    }
    let desired: BTreeMap<&str, &UnitRecord> = units.iter().map(|unit| (unit.id.as_str(), unit)).collect();
    {
        let mut delete = tx.prepare_cached("DELETE FROM \
            unit WHERE id = ?1")?;
        for id in stored.keys() {
            if !desired.contains_key(id.as_str()) {
                delete.execute(params![id])?;
            }
        }
    }
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR REPLACE INTO unit (id, stack, state, sha, pr, branch) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for unit in units {
            let unchanged = stored.get(unit.id.as_str()).is_some_and(|values| {
                *values == (unit.stack.clone(), unit.state.clone(), unit.sha.clone(), unit.pr.clone(), unit.branch.clone())
            });
            if unchanged {
                continue;
            }
            insert.execute(params![
                unit.id,
                unit.stack,
                unit.state,
                unit.sha,
                unit.pr,
                unit.branch
            ])?;
        }
    }
    // `verdict`, keyed by (unit, sha, ts): only `lane IS NULL` rows are eligible. A lane row
    // holding a desired key is left alone - never overwritten, never deleted.
    let mut stored: BTreeMap<(String, String, String), (Option<i64>, String, Option<String>)> =
        BTreeMap::new();
    let mut lane_keys: BTreeSet<(String, String, String)> = BTreeSet::new();
    {
        let mut statement = tx.prepare_cached("SELECT unit, sha, ts, pass, reason, verifier, lane FROM verdict")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let key: (String, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
            if row.get::<_, Option<String>>(6)?.is_some() {
                lane_keys.insert(key);
            } else {
                stored.insert(key, (row.get(3)?, row.get(4)?, row.get(5)?));
            }
        }
    }
    let desired: BTreeMap<(&str, &str, &str), &VerdictRecord> = verdicts
        .iter()
        .map(|verdict| ((verdict.unit.as_str(), verdict.sha.as_str(), verdict.ts.as_str()), verdict))
        .collect();
    {
        let mut delete = tx.prepare_cached(
            "DELETE FROM verdict WHERE unit = ?1 AND sha = ?2 AND ts = ?3 AND lane IS NULL",
        )?;
        for key in stored.keys() {
            if !desired.contains_key(&(key.0.as_str(), key.1.as_str(), key.2.as_str())) {
                delete.execute(params![key.0, key.1, key.2])?;
            }
        }
    }
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR REPLACE INTO verdict (unit, sha, ts, pass, reason, verifier, lane) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
        )?;
        for verdict in verdicts {
            let key = (verdict.unit.clone(), verdict.sha.clone(), verdict.ts.clone());
            if lane_keys.contains(&key) {
                continue;
            }
            let unchanged = stored
                .get(&key)
                .is_some_and(|values| *values == (verdict.pass, verdict.reason.clone(), verdict.verifier.clone()));
            if unchanged {
                continue;
            }
            insert.execute(params![
                verdict.unit,
                verdict.sha,
                verdict.ts,
                verdict.pass,
                verdict.reason,
                verdict.verifier
            ])?;
        }
    }
    // `landing`, keyed by tag: delete tags absent from the desired rows, replace only new or changed.
    let mut stored: BTreeMap<String, (String, Option<String>, String)> = BTreeMap::new();
    {
        let mut statement = tx.prepare_cached("SELECT tag, sha, ts, units FROM landing")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            stored.insert(row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?));
        }
    }
    let desired: BTreeMap<&str, &LandingRecord> =
        landings.iter().map(|landing| (landing.tag.as_str(), landing)).collect();
    {
        let mut delete = tx.prepare_cached("DELETE FROM landing WHERE tag = ?1")?;
        for tag in stored.keys() {
            if !desired.contains_key(tag.as_str()) {
                delete.execute(params![tag])?;
            }
        }
    }
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR REPLACE INTO landing (tag, sha, ts, units) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for landing in landings {
            let joined = landing.units.join(",");
            let unchanged = stored
                .get(landing.tag.as_str())
                .is_some_and(|values| *values == (landing.sha.clone(), landing.ts.clone(), joined.clone()));
            if unchanged {
                continue;
            }
            insert.execute(params![landing.tag, landing.sha, landing.ts, joined])?;
        }
    }
    Ok(())
}
