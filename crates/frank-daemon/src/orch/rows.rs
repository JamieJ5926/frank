//! The `lanes.tsv` row store: the next-id write, the load-time row reader, the one-row-per-lane
//! fold and the append. Every write is queued on the shared orch writer; the loop thread never
//! waits on the disk.
//! Source: moved from crates/frank-daemon/src/orch/mod.rs

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use frank_fs::ordered_writer::Ack;
use frank_lanes::children::one_line;

use super::{LANES_FILE, Lane, NEXT_ID_FILE, archive::Archive, orch_writer};

/// What the lanes.tsv and archive jobs share with the loop thread. Jobs update it on the writer
/// thread in submission order; the loop locks it only briefly, to read a size or to queue a job.
#[derive(Default)]
pub(super) struct Shared {
    /// lanes.tsv's size once every queued append has landed.
    pub(super) landed: u64,
    /// lanes.tsv's size after the last fold.
    pub(super) folded: u64,
    /// A lanes.tsv fold is queued and has not run.
    pub(super) fold_queued: bool,
    /// Undecodable lanes.tsv lines, carried so every fold writes them back.
    pub(super) unread: Vec<String>,
    /// True after a failed load read, which bars every fold: memory does not hold the file's rows.
    pub(super) load_failed: bool,
    /// The archive's size once every queued archive write has landed.
    pub(super) archive_landed: u64,
    /// The archive's size after the last fold.
    pub(super) archive_folded: u64,
    /// An archive fold is queued and has not run.
    pub(super) archive_fold_queued: bool,
    /// Rows whose archive write failed, as `(id, encoded row)`. Every lanes.tsv fold keeps them, and
    /// the next archive write retries them first.
    pub(super) stranded: Vec<(String, String)>,
    /// Counts the changes of `stranded`, which the roster reads, so a cache built from the roster drops.
    pub(super) stranded_epoch: u64,
    /// The number of the last lanes.tsv append, next-lane-id write or forget's fold queued. Each takes the next number
    /// when it is queued and a failure records that number, so a mark taken now covers exactly the writes queued before it.
    pub(super) failure_seq: u64,
    /// The latest failed lanes.tsv append, next-lane-id write or forget's fold of each lane, as `(its queued number, error)`.
    pub(super) failures: BTreeMap<String, (u64, String)>,
}

pub(super) type SharedRows = Arc<Mutex<Shared>>;

pub(super) fn new_shared() -> SharedRows {
    Arc::new(Mutex::new(Shared::default()))
}

pub(super) fn lock(shared: &SharedRows) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Records that the write numbered `seq` of `lane` failed, for the caller that waits on `lane`.
fn record_failure(shared: &SharedRows, lane: &str, seq: u64, message: &str) {
    lock(shared).failures.insert(lane.to_owned(), (seq, message.to_owned()));
}

/// Numbers a store write as it is queued. The number is the one a failure of that write records.
fn queue_number(shared: &SharedRows) -> u64 {
    let mut state = lock(shared);
    state.failure_seq += 1;
    state.failure_seq
}

/// Queues the write of the next id to `<store>/next-lane-id` through atomic_replace, which creates
/// the store directory. No fsync, as the `lanes.tsv` append has none. The ack resolves to the
/// write's result. `lane` is the lane being reserved, the one a failed write is reported to.
pub(super) fn write_next_id(store: &Path, shared: &SharedRows, lane: &str, next: u64) -> Ack<Result<(), String>> {
    let path = store.join(NEXT_ID_FILE);
    let bytes = format!("{next}\n").into_bytes();
    let job_shared = Arc::clone(shared);
    let lane = lane.to_owned();
    let seq = queue_number(shared);
    orch_writer().submit_acked(move || {
        let outcome = frank_fs::durable_write::atomic_replace(&path, &bytes)
            .map_err(|err| format!("{err:#}"));
        if let Err(message) = &outcome {
            record_failure(&job_shared, &lane, seq, message);
        }
        outcome
    })
}

/// The latest decoded row of each lane, in the order each id first appeared, plus every
/// non-empty line `decode` rejected. A rejected line stays out of the roster. The fold writes it
/// back, so a torn row or a row this build cannot read is not deleted.
pub(super) fn latest_rows(
    path: &Path,
    text: &str,
) -> (Vec<String>, BTreeMap<String, Lane>, Vec<String>, usize) {
    let mut order = Vec::new();
    let mut latest = BTreeMap::new();
    let mut unread = Vec::new();
    let mut decoded = 0usize;
    for line in text.lines() {
        let Some(lane) = Lane::decode(line) else {
            let why = one_line(line);
            eprintln!("frank-daemon: skipping unreadable lane row in {}: {why}", path.display());
            if !line.is_empty() {
                unread.push(line.to_owned());
            }
            continue;
        };
        decoded += 1;
        if !latest.contains_key(&lane.id) {
            order.push(lane.id.clone());
        }
        latest.insert(lane.id.clone(), lane);
    }
    (order, latest, unread, decoded)
}

/// The body an archive fold writes: one decoded row per lane, the latest, in first-seen order, then
/// every line that did not decode.
pub(super) fn compact_body(order: &[String], latest: &BTreeMap<String, Lane>, unread: &[String]) -> String {
    let mut body = String::new();
    for id in order {
        let Some(lane) = latest.get(id) else {
            continue;
        };
        body.push_str(&lane.encode());
        body.push('\n');
    }
    for line in unread {
        body.push_str(line);
        body.push('\n');
    }
    body
}

/// The lanes.tsv body a fold writes: the roster's rows in order, then the stranded rows the roster
/// does not hold, then every undecodable line.
fn lanes_body(roster: &[(String, Arc<Lane>)], stranded: &[(String, String)], unread: &[String]) -> String {
    let mut body = String::new();
    for (_, lane) in roster {
        body.push_str(&lane.encode());
        body.push('\n');
    }
    let roster_ids: HashSet<&str> = roster.iter().map(|(id, _)| id.as_str()).collect();
    for (id, line) in stranded {
        if !roster_ids.contains(id.as_str()) {
            body.push_str(line);
            body.push('\n');
        }
    }
    for line in unread {
        body.push_str(line);
        body.push('\n');
    }
    body
}

fn write_lanes(path: &Path, body: &str) -> Result<u64, String> {
    frank_fs::durable_write::atomic_replace(path, body.as_bytes())
        .map_err(|err| format!("cannot compact {}: {err}", path.display()))?;
    Ok(fs::metadata(path).map_or(0, |meta| meta.len()))
}

/// Queues a fold of `lanes.tsv` to `roster`, one `(id, lane)` per lane in roster order, encoded on
/// the writer thread. The job rewrites the file to the roster, the stranded rows and the undecodable
/// lines, whatever the file holds, so a row whose append failed is written too. After a failed load
/// read it writes nothing and fails. `waited` is the lane whose caller waits on this fold, the one a
/// failed fold is reported to.
pub(super) fn queue_fold(path: PathBuf, shared: &SharedRows, roster: Vec<(String, Arc<Lane>)>, waited: Option<&str>) {
    let job_shared = Arc::clone(shared);
    let waited = waited.map(|lane| (lane.to_owned(), queue_number(shared)));
    let snapshot = {
        let mut state = lock(shared);
        state.fold_queued = true;
        state.landed
    };
    let _ = orch_writer().submit(move || {
        let outcome = fold(&path, &job_shared, &roster);
        let mut state = lock(&job_shared);
        state.fold_queued = false;
        match outcome {
            Ok(size) => {
                // Appends that landed after the snapshot still count toward the next fold.
                state.landed = size + state.landed.saturating_sub(snapshot);
                state.folded = size;
            }
            Err(message) => {
                eprintln!("frank-daemon: {message}");
                // `record_failure` takes the lock this guard holds.
                drop(state);
                if let Some((lane, seq)) = &waited {
                    record_failure(&job_shared, lane, *seq, &message);
                }
            }
        }
    });
}

/// The fold job. Runs on the writer, so every append queued before it has landed.
fn fold(path: &Path, shared: &SharedRows, roster: &[(String, Arc<Lane>)]) -> Result<u64, String> {
    let (load_failed, stranded, unread) = {
        let state = lock(shared);
        (
            state.load_failed,
            state.stranded.clone(),
            state.unread.clone(),
        )
    };
    if load_failed {
        return Err(format!(
            "cannot compact {}: it could not be read at start, so its rows are not in memory",
            path.display()
        ));
    }
    write_lanes(path, &lanes_body(roster, &stranded, &unread))
}

/// Queues the append of `lane`'s row and returns at once. The ack resolves to the append's result
/// once the write has run, after every earlier store write.
pub(super) fn append_row(store: &Path, shared: &SharedRows, lane: &Lane) -> Ack<Result<(), String>> {
    queue_row(store, shared, lane, false)
}

/// [`append_row`] for a caller with no one to hand the result to: a failed write is printed from
/// the job with the lane id.
pub(super) fn append_row_logged(store: &Path, shared: &SharedRows, lane: &Lane) {
    let _ = queue_row(store, shared, lane, true);
}

fn queue_row(store: &Path, shared: &SharedRows, lane: &Lane, log: bool) -> Ack<Result<(), String>> {
    let mut row = lane.encode();
    row.push('\n');
    let bytes = row.len() as u64;
    let store = store.to_owned();
    let id = lane.id.clone();
    let job_shared = Arc::clone(shared);
    let seq = {
        let mut state = lock(shared);
        state.landed += bytes;
        state.failure_seq += 1;
        state.failure_seq
    };
    orch_writer().submit_acked(move || {
        let path = store.join(LANES_FILE);
        let outcome = fs::create_dir_all(&store)
            .and_then(|()| {
                // A torn last row gets its newline first, so this row starts on its own line.
                if Archive::torn_tail(&path)? {
                    row.insert(0, '\n');
                }
                fs::OpenOptions::new().create(true).append(true).open(&path)
            })
            .and_then(|mut file| file.write_all(row.as_bytes()))
            .map_err(|err| err.to_string());
        if let Err(message) = &outcome {
            record_failure(&job_shared, &id, seq, message);
        }
        if log && let Err(message) = &outcome {
            eprintln!("frank-daemon: lane store write failed for {id}: {message}");
        }
        outcome
    })
}
