//! The placed-lane half of `frank doctor`'s lanes row: a running lane mirrored from another
//! machine that has gone silent past cross-machine model waits. Split out of `doctor.rs` so the
//! lanes check stays a row renderer; the bloat gate counts lines per file, not per module.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use frank_rpc::protocol::{LaneRow, RowKind};
use frank_types::LaneState;

use crate::doctor::Check;

/// The lanes row's placed half: `"{running} running"` when no placed lane is silent, else a
/// failure naming each silent lane, its idle minutes and its machine, with `lane show` as the fix.
pub(crate) fn lanes_row(running: usize, rows: &[LaneRow], now: SystemTime) -> Check {
    let silent = silent_placed(rows, now);
    if silent.is_empty() {
        return Check::pass("lanes", format!("{running} running"));
    }
    let named: Vec<String> = silent
        .iter()
        .map(|(lane, minutes, host)| format!("{lane} ({minutes}m, {host})"))
        .collect();
    let ids: Vec<&str> = silent.iter().map(|(lane, _, _)| lane.as_str()).collect();
    Check::fail(
        "lanes",
        format!(
            "{running} running; {} placed {} silent {}m or more: {}",
            silent.len(),
            if silent.len() == 1 { "lane" } else { "lanes" },
            PLACED_SILENT_MINUTES,
            named.join(", ")
        ),
        ids.iter()
            .map(|id| format!("frank lane show {id}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// Minutes without activity after which `frank doctor` fails a running lane placed on another
/// machine. `lanes.stallSecs` (default 90 s) bounds one in-flight tool or model wait, so it is
/// too short for a placed lane's silence across machines; no doctor setting names a suitable
/// bound, so this row's does.
pub(crate) const PLACED_SILENT_MINUTES: u64 = 10;

/// Whether `row` runs on another machine: it mirrors a remote lane, or its placement word names
/// a machine other than `local` (`placed=<machine> why=...`). `placed=pending` names no machine.
fn placed_away(row: &LaneRow) -> bool {
    if row.remote.is_some() {
        return true;
    }
    let machine = row
        .placed
        .strip_prefix("placed=")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or("");
    !machine.is_empty() && machine != "local" && machine != "pending"
}

/// The lane's last activity time. A mirror's peer-stamped times are the peer's clock, so its
/// synced transcript (whose write times are this machine's) is read first; the peer-stamped
/// newest of last event and last model chunk stands in only when no transcript exists. A local
/// lane reads that peer-stamped time first, then its transcript. `None` when the row carries
/// neither.
fn last_activity(row: &LaneRow) -> Option<SystemTime> {
    let transcript = || {
        let (created, modified) = crate::status::clocks(row);
        [created, modified].into_iter().flatten().max()
    };
    if row.remote.is_some() {
        return transcript().or_else(|| peer_stamped(row));
    }
    peer_stamped(row).or_else(transcript)
}

/// The newest of the row's last event and last model chunk, in the peer's own clock.
fn peer_stamped(row: &LaneRow) -> Option<SystemTime> {
    [row.last_event_at, row.last_chunk_at]
        .into_iter()
        .flatten()
        .max()
        .map(|ms| UNIX_EPOCH + Duration::from_millis(ms))
}

/// The running placed lanes silent past [`PLACED_SILENT_MINUTES`] at `now`: lane id, whole
/// minutes since its last activity, and the machine it runs on. A lane with no activity time is
/// left alone. A lane is silent only when the placing daemon's `stalled` flag is up. The daemon
/// raises `stalled` only with nothing in flight: no tool call, yield hold or open model request
/// (`agent_tree::is_stalled`), and a provider outage wait keeps its lane's last event fresh only
/// after it announces a retry (`wait_for_outage` emits `RetryScheduled` only when
/// `announced > 0`). With `retry.maxRetries = 0` it announces none, so a lane waiting out a
/// provider outage can read silent.
pub(crate) fn silent_placed(rows: &[LaneRow], now: SystemTime) -> Vec<(String, u64, String)> {
    let threshold = Duration::from_secs(PLACED_SILENT_MINUTES * 60);
    rows.iter()
        .filter(|row| {
            row.kind == RowKind::Lane
                && row.state == LaneState::Running
                && placed_away(row)
                && row.stalled
        })
        .filter_map(|row| {
            let idle = now.duration_since(last_activity(row)?).ok()?;
            (idle >= threshold).then(|| {
                let host = row.remote.as_ref().map_or_else(
                    || row.host.clone(),
                    |remote| remote.machine.clone(),
                );
                (row.lane.clone(), idle.as_secs() / 60, host)
            })
        })
        .collect()
}
