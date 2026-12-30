//! The lane rows the changed-file walk does not offer. `archive_lanes` builds rows from the transcripts the walk
//! found changed; two kinds of lane transcript are not among them, and this module writes their rows.

use super::tool_rows::{keyed_by_session, transcripts_without_lane_run};
use super::lane_run::DEFAULT_PROFILE;
use super::*;

/// Appends to `runs` the lane rows of the transcripts the walk does not offer: the `session:`-keyed rows a record
/// now names, the rows a record now disagrees with, and the lane transcripts whose checkpoint
/// is current with no row. `runs` is written after this returns.
#[allow(clippy::too_many_arguments)]
pub(super) fn lanes_outside_the_walk<'a>(
    conn: &Connection,
    records: &[(Option<PathBuf>, Option<&OsStr>, &'a LaneRecord)],
    record_for: impl Fn(&str) -> Option<&'a LaneRecord>,
    runs: &mut Vec<LaneRun>,
    ledgers: &mut HashMap<PathBuf, Vec<ChildEntry>>,
    reviewer_seat: &str,
    wait_log: Option<&Path>,
    playbook_of: fn(&str) -> Option<String>,
    report: &mut Report,
) -> anyhow::Result<()> {
    // A row an earlier pass keyed `session:<id>` for a lane whose record arrived later stays until
    // its transcript changes again, which a finished lane's never does. The records repair those:
    // a `session:`-keyed row whose transcript a record now names is rebuilt from the record, with
    // the source and workspace the row already carries. A row a record now disagrees with is rebuilt
    // the same way: the daemon settles or renames a lane after its transcript's last write.
    let mut repair = keyed_by_session(conn)?;
    repair.extend(record_disagreeing(conn, records)?);
    let mut claimed = Claimed::of(runs);
    for (transcript, source, workspace) in &repair {
        let path = PathBuf::from(transcript);
        let name = path.file_name().map(plain_name);
        // The first loop already parsed a transcript that is also in `best`. Reading the keyed set
        // before those upserts would otherwise parse it again and count `lanes_written` twice.
        if claimed.holds(transcript) {
            continue;
        }
        let Some(record) = record_for(transcript) else {
            continue;
        };
        let manager = match SessionManager::open_read_only_lenient(&path) {
            Ok(manager) => manager,
            Err(error) => {
                report
                    .warnings
                    .push(format!("{}: {error:#}", path.display()));
                continue;
            }
        };
        let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        report.parsed.record(bytes);
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let siblings = ledgers.entry(dir.clone()).or_insert_with(|| read(&dir));
        let ledger = siblings
            .iter()
            .find(|child| child.transcript.as_deref().and_then(Path::file_name) == name);
        let children = read(&child_dir(&path));
        let run = lane_run(&LaneInput {
            playbook_of,
            path: &path,
            source,
            workspace: workspace.clone(),
            manager: &manager,
            record: Some(record),
            ledger,
            children: &children,
            reviewer_seat,
            wait_log,
        })?;
        report.lanes_written += 1;
        claimed.claim(&run.transcript);
        runs.push(run);
    }
    // A checkpoint can be written with no lane row: a pass commits each file's checkpoint before its lane rows,
    // so a pass that stops between them leaves a transcript that reads as current and is never offered again.
    // Each such lane transcript is parsed once more and its row written here.
    for (transcript, source, workspace, flag) in transcripts_without_lane_run(conn)? {
        let path = PathBuf::from(&transcript);
        let name = path.file_name().map(plain_name);
        if claimed.holds(&transcript) {
            continue;
        }
        // A row with no flag is classified once from its header; a root is then never read again.
        if flag.is_none() {
            let is_lane = match session_header(&path) {
                Ok(Some(header)) => header.is_lane(),
                Ok(None) => false,
                Err(_) => continue,
            };
            conn.execute(
                "UPDATE archived_file SET lane = ?1 WHERE path = ?2",
                params![is_lane, transcript],
            )?;
            if !is_lane {
                continue;
            }
        }
        let manager = match SessionManager::open_read_only_lenient(&path) {
            Ok(manager) => manager,
            Err(error) => {
                report
                    .warnings
                    .push(format!("{}: {error:#}", path.display()));
                continue;
            }
        };
        let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        report.parsed.record(bytes);
        let dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let siblings = ledgers.entry(dir.clone()).or_insert_with(|| read(&dir));
        let ledger = siblings
            .iter()
            .find(|child| child.transcript.as_deref().and_then(Path::file_name) == name);
        let record = record_for(transcript.strip_suffix(".zst").unwrap_or(&transcript));
        let children = read(&child_dir(&path));
        let run = lane_run(&LaneInput {
            playbook_of,
            path: &path,
            source: &source,
            workspace: workspace.clone(),
            manager: &manager,
            record,
            ledger,
            children: &children,
            reviewer_seat,
            wait_log,
        })?;
        report.lanes_written += 1;
        claimed.claim(&run.transcript);
        runs.push(run);
    }
    Ok(())
}

/// The transcripts and file names of the lane rows held so far: the two keys a candidate transcript is checked
/// against. A candidate is held when a row has its transcript, or a row has its file name (a missing file name
/// matches a missing one, as `Option` equality does).
#[derive(Default)]
struct Claimed {
    transcripts: HashSet<String>,
    names: HashSet<Option<std::ffi::OsString>>,
}

impl Claimed {
    fn of(runs: &[LaneRun]) -> Self {
        let mut claimed = Self::default();
        for run in runs {
            claimed.claim(&run.transcript);
        }
        claimed
    }

    fn claim(&mut self, transcript: &str) {
        self.transcripts.insert(transcript.to_owned());
        self.names
            .insert(Path::new(transcript).file_name().map(OsStr::to_owned));
    }

    fn holds(&self, transcript: &str) -> bool {
        self.transcripts.contains(transcript)
            || self
                .names
                .contains(&Path::new(transcript).file_name().map(OsStr::to_owned))
    }
}

/// The `lane_runs` rows (transcript, source, workspace) that differ from the record naming their transcript: in
/// state, or, on that record's own row, in label, branch, seat, profile or a write lane's head. The walk reads a
/// transcript only while its checkpoint is stale, so a lane whose record changes after its last write keeps what
/// it had at that write until this repair runs. A field the record lacks is not compared, as the rebuild can fill
/// it from elsewhere. A landed row stored `completed` over a failed, cancelled or budget record agrees with it,
/// as `LANDED_HOLDS_NO_FAILURE` rewrote it.
fn record_disagreeing(
    conn: &Connection,
    records: &[(Option<PathBuf>, Option<&OsStr>, &LaneRecord)],
) -> rusqlite::Result<Vec<(String, String, String)>> {
    let named: HashMap<&Path, &LaneRecord> = records
        .iter()
        .filter_map(|(path, _, record)| path.as_deref().map(|path| (path, *record)))
        .collect();
    let named_by_name: std::collections::HashMap<&OsStr, &LaneRecord> = records
        .iter()
        .filter_map(|(_, name, record)| name.map(|name| (name, *record)))
        .collect();
    let mut statement = conn.prepare(
        "SELECT transcript, state, source, workspace, landed, lane, label, branch, seat, profile, head FROM lane_runs",
    )?;
    let mut rows = statement.query([])?;
    let mut disagreeing = Vec::new();
    while let Some(row) = rows.next()? {
        let transcript = row.get::<_, String>(0)?;
        let name = Path::new(&transcript).file_name().map(plain_name);
        let Some(record) = named
            .get(Path::new(&transcript))
            .copied()
            .or_else(|| name.and_then(|name| named_by_name.get(name).copied()))
        else {
            continue;
        };
        let state = row.get::<_, Option<String>>(1)?;
        let state_differs = match record.state.as_deref() {
            Some(settled) => {
                let completed_by_landing = row.get::<_, bool>(4)?
                    && state.as_deref() == Some("completed")
                    && matches!(settled, "failed" | "cancelled" | "budget");
                state.as_deref() != Some(settled) && !completed_by_landing
            }
            None => false,
        };
        let differs = |column: usize, value: &Option<String>| -> rusqlite::Result<bool> {
            Ok(match value.as_deref() {
                Some(value) => row.get::<_, Option<String>>(column)?.as_deref() != Some(value),
                None => false,
            })
        };
        let profile = record.profile.clone().filter(|name| name != DEFAULT_PROFILE);
        let renamed = row.get::<_, String>(5)? == record.id
            && (differs(6, &record.label)?
                || differs(7, &record.branch)?
                || differs(8, &record.seat)?
                || differs(9, &profile)?
                || (record.write && differs(10, &record.head)?));
        if state_differs || renamed {
            disagreeing.push((transcript, row.get(2)?, row.get(3)?));
        }
    }
    Ok(disagreeing)
}

/// Closes stored `running` lane rows whose transcript file is gone. A settled roster record closes its row
/// to the record's state; with no record naming the lane, a non-empty missing transcript closes it as failed.
/// Rows whose transcript still exists, and rows a running record still names, are left alone.
pub(super) fn close_stale_running(
    conn: &Connection,
    records: &[(Option<PathBuf>, Option<&OsStr>, &LaneRecord)],
    now_ms: i64,
) -> rusqlite::Result<usize> {
    let mut by_lane: HashMap<&str, &LaneRecord> = HashMap::new();
    for (_, _, record) in records {
        by_lane.insert(record.id.as_str(), *record);
    }
    let mut statement = conn.prepare("SELECT lane, transcript FROM lane_runs WHERE state = 'running'")?;
    let running = statement
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);
    let mut closed = 0;
    for (lane, transcript) in running {
        let path = Path::new(&transcript);
        let plain = plain_path(path);
        let compressed = PathBuf::from(format!("{}.zst", plain.display()));
        let exists = !transcript.is_empty()
            && [plain, compressed]
                .iter()
                .any(|candidate| fs::metadata(candidate).map(|meta| meta.is_file()).unwrap_or(false));
        if exists {
            continue;
        }
        let record = by_lane.get(lane.as_str()).copied().or_else(|| {
            let name = path.file_name().map(plain_name);
            records
                .iter()
                .rev()
                .find(|(resolved, file, record)| {
                    resolved.as_deref() == Some(path)
                        || record.transcript.as_deref() == Some(transcript.as_str())
                        || (name.is_some() && *file == name)
                })
                .map(|(_, _, record)| *record)
        });
        match record {
            Some(rec) => {
                if rec.state.as_deref().is_some_and(|s| LaneState::from_word(s).is_settled()) {
                    let stub = super::lane_run::lane_run_from_record(rec, rec.parent.clone());
                    closed += conn.execute(
                        "UPDATE lane_runs SET state = ?1, updated_at_ms = ?2, error = ?3 WHERE lane = ?4 AND state = 'running'",
                        params![stub.state, now_ms, stub.error, lane],
                    )?;
                }
            }
            None if !transcript.is_empty() => {
                closed += conn.execute(
                    "UPDATE lane_runs SET state = 'failed', updated_at_ms = ?1, error = ?2 WHERE lane = ?3 AND state = 'running'",
                    params![now_ms, "the lane's transcript is gone and no lane roster row names it; the archive closed a stale running row", lane],
                )?;
            }
            None => {}
        }
    }
    Ok(closed)
}

