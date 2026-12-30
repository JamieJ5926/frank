use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use frank_fs::path_utils::resolve_under;
use frank_settings::daemon::DaemonSettings;

use super::{LaneRecord, newest_in_chain, transcript_successors};

/// The lane records the daemon's archive and `lanes.tsv` hold, in file order: the archive first, so
/// a lane a revive restored and settled again has its later row last. Fields are positional in
/// the daemon's row order (`frank-daemon::orch::registry::Lane::encode`) and use its escape form
/// (`n`, or `s` plus a backslash-escaped text); a short row from an older daemon or a bad field
/// drops that lane. A missing store is no records, not an error. The shared pass reads this for
/// every caller that passes no records of its own, which today is both the command and the
/// daemon's interval; `Flags.lanes` stays for a caller that holds its rows in memory.
pub fn lanes_tsv_records(agent_dir: &Path, settings: &frank_settings::Settings) -> Vec<LaneRecord> {
    let daemon = settings.get::<DaemonSettings>();
    let dir = resolve_under(agent_dir, &daemon.dir, "daemon", "daemon.dir")
        .unwrap_or_else(|_| agent_dir.join("daemon"));
    // Callers take the last record that names a transcript as the lane's own state (`archive_lanes`,
    // `judge::transcripts_of`), so the rows keep their file order and no earlier row is dropped.
    let (mut records, mut successors) = (Vec::new(), HashMap::new());
    for file in [frank_types::LANES_ARCHIVE_FILE, "lanes.tsv"] {
        let Ok(text) = fs::read_to_string(dir.join(file)) else { continue; };
        for (record, revived_from) in text.lines().filter_map(lane_record_with_revive) {
            if let Some(old) = revived_from && old != record.id { successors.insert(old, record.id.clone()); }
            records.push(record);
        }
    }
    for (old, new) in transcript_successors(&records) { successors.entry(old).or_insert(new); }
    if !successors.is_empty() {
        for r in &mut records {
            if let Some(p) = r.parent.as_deref() {
                let resolved = newest_in_chain(&successors, p);
                if resolved != p { r.parent = Some(resolved.to_owned()); }
            }
        }
    }
    records
}

/// The lane TSV rows the repeat check can still refuse on: every row whose settle time is at or
/// after `since_ms`, plus every row with no settle time (a running lane, an older row), since a
/// transcript mtime is at or before its settle time. No successor linking and no path resolution:
/// the repeat check reads the records' own fields only.
pub fn lanes_tsv_records_since(
    agent_dir: &Path, settings: &frank_settings::Settings, since_ms: i64,
) -> Vec<LaneRecord> {
    let daemon = settings.get::<DaemonSettings>();
    let dir = resolve_under(agent_dir, &daemon.dir, "daemon", "daemon.dir")
        .unwrap_or_else(|_| agent_dir.join("daemon"));
    lanes_tsv_records_in(&dir, since_ms)
}

/// `lanes_tsv_records_since` over the daemon directory `dir`, the one whose archive and `lanes.tsv`
/// a daemon writes its lane roster to. A caller that resolves another daemon's directory passes it here.
pub fn lanes_tsv_records_in(dir: &Path, since_ms: i64) -> Vec<LaneRecord> {
    let mut records = Vec::new();
    for file in [frank_types::LANES_ARCHIVE_FILE, "lanes.tsv"] {
        let Ok(text) = fs::read_to_string(dir.join(file)) else { continue; };
        for line in text.lines() {
            let settled_s = line.split('\t').nth(LANE_ROW_SETTLED_AT).and_then(|s| field_opt(s).flatten());
            let in_window = match settled_s.and_then(|s| s.parse::<u64>().ok()) {
                Some(settled_s) => settled_s as i64 * 1000 >= since_ms,
                None => true,
            };
            if !in_window { continue; }
            let Some((record, _)) = lane_record_with_revive(line) else { continue; };
            records.push(record);
        }
    }
    records
}

/// The main checkout of `lane`: the `project` column of its newest row under the daemon directory
/// `dir`, a row in `lanes.tsv` being newer than one in the archive.
pub(super) fn lane_project(dir: &Path, lane: &str) -> Option<PathBuf> {
    ["lanes.tsv", frank_types::LANES_ARCHIVE_FILE].iter().find_map(|file| {
        let text = fs::read_to_string(dir.join(file)).ok()?;
        let row = text.lines().rev().find(|line| line.split('\t').next() == Some(lane))?;
        Some(row.split('\t').nth(LANE_ROW_PROJECT).and_then(|field| field_opt(field).flatten()))
    })?.map(PathBuf::from)
}

const LANE_ROW_ID: usize = 0; const LANE_ROW_PARENT: usize = 1; const LANE_ROW_DEPTH: usize = 2;
const LANE_ROW_SEAT: usize = 3; const LANE_ROW_STATE: usize = 5; const LANE_ROW_ERROR: usize = 9;
const LANE_ROW_REPORT: usize = 10; const LANE_ROW_TRANSCRIPT: usize = 16; const LANE_ROW_BRANCH: usize = 18;
const LANE_ROW_HEAD: usize = 19; const LANE_ROW_WRITE: usize = 22; const LANE_ROW_LABEL: usize = 27;
const LANE_ROW_REVIVED_FROM: usize = 31; const LANE_ROW_SETTLED_AT: usize = 38;
const LANE_ROW_PROJECT: usize = 39;
const LANE_ROW_PROFILE: usize = 41; const LANE_ROW_STARTED_AT: usize = 49;

fn lane_record_with_revive(line: &str) -> Option<(LaneRecord, Option<String>)> {
    let f: Vec<&str> = line.split('\t').collect();
    if f.len() <= LANE_ROW_LABEL { return None; }
    let opt = |i: usize| f.get(i).and_then(|s| field_opt(s).flatten());
    let secs = |i: usize| opt(i).and_then(|s| s.parse::<u64>().ok());
    Some((LaneRecord {
        revived_from: opt(LANE_ROW_REVIVED_FROM), started_at: secs(LANE_ROW_STARTED_AT), settled_at: secs(LANE_ROW_SETTLED_AT),
        id: field_text(f[LANE_ROW_ID])?, label: opt(LANE_ROW_LABEL), parent: opt(LANE_ROW_PARENT),
        depth: f[LANE_ROW_DEPTH].parse().ok(), seat: field_text(f[LANE_ROW_SEAT]),
        branch: opt(LANE_ROW_BRANCH), head: opt(LANE_ROW_HEAD), state: field_text(f[LANE_ROW_STATE]),
        error: opt(LANE_ROW_ERROR), report: opt(LANE_ROW_REPORT), transcript: opt(LANE_ROW_TRANSCRIPT),
        profile: opt(LANE_ROW_PROFILE), write: opt(LANE_ROW_WRITE).is_some(),
    }, opt(LANE_ROW_REVIVED_FROM)))
}

/// Undoes the daemon's row escaping: backslash escapes for tab, newline, carriage return and
/// backslash itself.
fn field_text(field: &str) -> Option<String> {
    if !field.contains('\\') {
        return Some(field.to_owned());
    }
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        out.push(match chars.next()? {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            '\\' => '\\',
            _ => return None,
        });
    }
    Some(out)
}

/// The optional field form: `n` is absent, anything else is `s` plus escaped text.
fn field_opt(field: &str) -> Option<Option<String>> {
    if field == "n" {
        return Some(None);
    }
    Some(Some(field_text(field.strip_prefix('s')?)?))
}
