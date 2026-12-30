//! Pool reconciliation for the stale-retry coalescer: close units whose refused head a
//! detached batch landed (the batch outcome lives in `stale-batches.tsv`).

use std::path::Path;

/// Close pool units whose refused head a detached stale batch later landed.
pub(crate) fn close_stale_landed(
    daemon_dir: &Path,
    root: &Path,
    units: &[frank_orch::pool::Unit],
    audit: &frank_orch::pool::Audit,
) {
    use frank_orch::pool;
    let path = daemon_dir.join("stale-batches.tsv");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            eprintln!("frank-daemon: refill: reading stale-batches.tsv: {error}");
            return;
        }
    };
    // Correlate by the batch id in the unit's refusal note (exact identity: a fast
    // landing still reconciles, two units quoting one head never share a receipt).
    // Notes without a batch id fall back to sha8 + landed-at-or-after-entry (ms-compared).
    let rows: Vec<(i64, &str, &str)> = text
        .lines()
        .filter_map(|line| {
            let mut cols = line.split('\t');
            let secs: i64 = cols.next()?.parse().ok()?;
            if cols.next()? != "landed" {
                return None;
            }
            let sha = cols.next()?;
            let _branch = cols.next()?;
            let batch = cols.next()?.strip_prefix("batch=")?;
            Some((secs, sha, batch))
        })
        .collect();
    for unit in units
        .iter()
        .filter(|unit| unit.state == pool::FAILED || unit.state == pool::BLOCKED)
    {
        let note_batch = unit
            .note
            .split_whitespace()
            .find_map(|w| w.strip_prefix("batch="));
        let landed = rows.iter().rev().find_map(|&(secs, sha, batch)| {
            let named = match note_batch {
                Some(id) => batch == id,
                None => sha.get(..8).is_some_and(|head| unit.note.contains(head)),
            };
            named.then_some((secs, sha))
        });
        let Some((secs, sha)) = landed else {
            continue;
        };
        if note_batch.is_none() {
            let entered = match audit.entered_at(&unit.id, &unit.state) {
                Ok(entered) => entered,
                Err(error) => {
                    eprintln!("frank-daemon: refill: unit {} stayed blocked: {error}", unit.id);
                    None
                }
            };
            let after_block = entered.is_some_and(|entered| {
                chrono::DateTime::parse_from_rfc3339(entered)
                    .is_ok_and(|at| secs * 1000 + 999 >= at.timestamp_millis())
            });
            if !after_block { continue; }
        }
        match pool::land_from(root, &unit.id, &unit.state, sha) {
            Ok(true) => eprintln!(
                "frank-daemon: refill: unit {} landed by a stale batch at {}; closed landed",
                unit.id,
                sha.get(..8).unwrap_or(sha)
            ),
            Ok(false) => {}
            Err(error) => eprintln!(
                "frank-daemon: refill: unit {} stayed blocked: {error}",
                unit.id
            ),
        }
    }
}
