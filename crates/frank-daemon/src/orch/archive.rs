//! The settled lanes the roster retired: `lanes-archive.tsv` in the store, one row per lane in the
//! `lanes.tsv` format. A settled lane leaves the hot roster only after its row is queued here, so
//! `frank lane show` still answers for it and a revive can bring it back ([`Orch::restore`]).
//!
//! The pattern is a reference harness's `session_archive` (crates/pa-daemon/src/session_archive.rs): an
//! archive beside the live store, a move in, a restore out, and a fold that drops what has aged out.

use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use frank_fs::ordered_writer::Ack;
use frank_panel_wire::LaneTier;
use frank_rpc::protocol::LaneBudget;
use frank_types::LANES_ARCHIVE_FILE;

use super::budget::Budget;
use super::registry::{IdleState, LaneState, Remote};
use super::rows::{SharedRows, compact_body, latest_rows, lock};
use super::{Lane, lane_seq, orch_writer, result_fresh};

/// A row's place in admission order: the lane number, then the id for a lane this daemon did not mint.
type OrderKey = (Option<u64>, String);

fn order_key(id: &str) -> OrderKey {
    (lane_seq(id), id.to_owned())
}

fn archive_path(store: &Path) -> PathBuf {
    store.join(LANES_ARCHIVE_FILE)
}

/// The fields [`super::Orch::known_rows`] callers and transcript filtering read, kept beside the
/// encoded row so walking the archive does not re-decode every row.
pub(super) struct ArchivedRow {
    label: Option<String>,
    state: LaneState,
    seat: String,
    cost_micros: Option<u64>,
    budget_usd_micros: Option<u64>,
    parent: Option<String>,
    transcript: Option<PathBuf>,
    branch: Option<String>,
    head: Option<String>,
    cwd: Option<PathBuf>,
    project: Option<PathBuf>,
    write: bool,
    shares_checkout: bool,
    session: Option<String>,
    remote: Option<Remote>,
    settled_at: Option<u64>,
    revived_from: Option<String>,
}

impl ArchivedRow {
    fn from_lane(lane: &Lane) -> Self {
        Self {
            label: lane.label.clone(),
            state: lane.state,
            seat: lane.seat.clone(),
            cost_micros: lane.cost_micros,
            budget_usd_micros: lane.budget.max_usd_micros,
            parent: lane.parent.clone(),
            transcript: lane.transcript.clone(),
            branch: lane.branch.clone(),
            head: lane.head.clone(),
            cwd: lane.cwd.clone(),
            project: lane.project.clone(),
            write: lane.write,
            shares_checkout: lane.shares_checkout,
            session: lane.session.clone(),
            remote: lane.remote.clone(),
            settled_at: lane.settled_at,
            revived_from: lane.revived_from.clone(),
        }
    }

    pub(super) fn to_lane(&self, id: &str) -> Lane {
        Lane {
            id: id.to_owned(),
            label: self.label.clone(),
            state: self.state,
            seat: self.seat.clone(),
            model: None,
            thinking: None,
            tokens: None,
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            cost_micros: self.cost_micros,
            action: String::new(),
            placed: String::new(),
            error: None,
            report: None,
            budget: Budget {
                max_usd_micros: self.budget_usd_micros,
                ..Budget::default()
            },
            parent: self.parent.clone(),
            transcript: self.transcript.clone(),
            depth: 0,
            active: false,
            idle: IdleState::Untracked,
            key: None,
            branch: self.branch.clone(),
            head: self.head.clone(),
            start_head: None,
            cwd: self.cwd.clone(),
            hub_cwd: None,
            project: self.project.clone(),
            write: self.write,
            shares_checkout: self.shares_checkout,
            session: self.session.clone(),
            remote: self.remote.clone(),
            workflow: None,
            settled_at: self.settled_at,
            started_at: None,
            tool_ceiling: None,
            revived_from: self.revived_from.clone(),
            revived_by: None,
            launch_model: None,
            model_grants: BTreeMap::new(),
            role_routes: BTreeMap::new(),
            chain: Vec::new(),
            seat_named: Vec::new(),
            judge: None,
            width_cap: None,
            casualty_at: None,
            playbook: None,
            deliverable: None,
            priority: None,
            profile: None,
            trust: None,
            approval_mode: None,
            review_head: String::new(),
            tier: LaneTier::Worker,
            gate_handoff: false,
            result_check: false,
            approval_target: None,
            mail_owed: None,
            set_budget: LaneBudget::default(),
            report_to: None,
            mail_home: None,
            extra_fields: Vec::new(),
            settles: 0,
        }
    }
}

/// The archive held in memory: the encoded latest decodable row of each lane, which is what the file
/// decodes to, plus a compact decoded side table kept in sync with `rows`. Rows stay encoded so a settled
/// lane's full row stays its text. [`Archive::append`] and [`Archive::fold`] update `rows` when they are
/// queued, and the file follows once the writer runs them, so `rows` equals a fresh [`Archive::open`] once
/// the queue drains.
pub struct Archive {
    store: PathBuf,
    rows: BTreeMap<OrderKey, Box<str>>,
    decoded: BTreeMap<OrderKey, ArchivedRow>,
    shared: SharedRows,
}

impl Archive {
    /// An archive that holds no rows and has not read its file: what a new orchestrator holds until
    /// [`Orch::load`] opens the store.
    pub fn empty(store: &Path, shared: SharedRows) -> Self {
        Self {
            store: store.to_owned(),
            rows: BTreeMap::new(),
            decoded: BTreeMap::new(),
            shared,
        }
    }

    /// The archive a store holds, read once. A missing file is empty; another read error is printed and
    /// the archive starts empty.
    pub fn open(store: &Path, shared: SharedRows) -> Self {
        let mut archive = Self::empty(store, shared);
        let path = archive_path(store);
        let text = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                eprintln!("frank-daemon: cannot read {}: {err}", path.display());
                Vec::new()
            }
        };
        // Lossy decode: a crash can cut a multi-byte character off the last row, and that row alone must not
        // hide every archived lane. A later row for a lane wins over an earlier one. Each row is kept as its
        // line beside its compact decoded fields.
        for line in String::from_utf8_lossy(&text).lines() {
            if let Some(lane) = Lane::decode(line) {
                let key = order_key(&lane.id);
                archive.decoded.insert(key.clone(), ArchivedRow::from_lane(&lane));
                archive.rows.insert(key, line.into());
            }
        }
        let landed = fs::metadata(&path).map_or(0, |meta| meta.len());
        lock(&archive.shared).archive_landed = landed;
        archive
    }

    /// Whether `path` ends in a row a crash left without its newline.
    /// A missing or empty file is not torn.
    pub(super) fn torn_tail(path: &Path) -> std::io::Result<bool> {
        let mut file = match fs::File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        if file.metadata()?.len() == 0 {
            return Ok(false);
        }
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        Ok(last[0] != b'\n')
    }

    /// Queues the append of `lanes` and takes them into `rows` at once. The write runs on the orch
    /// writer after every earlier archive write. A write that fails leaves its rows in
    /// `Shared::stranded`, so lanes.tsv keeps them and the next append retries them first.
    fn queue(&mut self, lanes: &[&Lane], log: bool) -> Ack<Result<(), String>> {
        let mut new = Vec::with_capacity(lanes.len());
        for lane in lanes {
            let encoded = lane.encode();
            if let Some(decoded_lane) = Lane::decode(&encoded) {
                let key = order_key(&lane.id);
                self.decoded.insert(key.clone(), ArchivedRow::from_lane(&decoded_lane));
                self.rows.insert(key, encoded.as_str().into());
            }
            new.push((lane.id.clone(), encoded));
        }
        let store = self.store.clone();
        let shared = Arc::clone(&self.shared);
        orch_writer().submit_acked(move || {
            let outcome = append_job(&store, &shared, new);
            if log && let Err(message) = &outcome {
                eprintln!("frank-daemon: lane archive write failed: {message}");
            }
            outcome
        })
    }

    /// Queues the append of `lanes`; the ack resolves to the write's result. A lane whose write fails
    /// stays in lanes.tsv until a later append lands it.
    pub fn append(&mut self, lanes: &[&Lane]) -> Ack<Result<(), String>> {
        self.queue(lanes, false)
    }

    /// [`Archive::append`] for a caller with no one to hand the result to: a failed write is printed
    /// from the job.
    pub fn append_logged(&mut self, lanes: &[&Lane]) {
        let _ = self.queue(lanes, true);
    }

    /// The archived row of lane `id`: the last row that names it, decoded for this call. `None` when the
    /// archive holds no readable row for it.
    pub fn get(&self, id: &str) -> Option<Lane> {
        self.rows.get(&order_key(id)).and_then(|row| Lane::decode(row))
    }

    /// The latest decodable row of every lane the archive holds, decoded in admission order. Rows this
    /// build cannot decode are skipped.
    pub fn rows(&self) -> impl Iterator<Item = Lane> + '_ {
        self.rows.values().filter_map(|row| Lane::decode(row))
    }

    /// The archive's `(lane id, encoded row)` pairs in admission order, without decoding them.
    pub fn encoded_rows(&self) -> impl DoubleEndedIterator<Item = (&str, &str)> + '_ {
        self.rows
            .iter()
            .map(|((_, id), row)| (id.as_str(), row.as_ref()))
    }

    pub(super) fn decoded_rows(&self) -> impl DoubleEndedIterator<Item = (&str, &ArchivedRow)> + '_ {
        self.decoded.iter().map(|((_, id), row)| (id.as_str(), row))
    }

    pub(super) fn cached_lane(&self, id: &str) -> Option<Lane> {
        self.decoded.get(&order_key(id)).map(|row| row.to_lane(id))
    }

    /// The lane id of every row the archive holds, in admission order, without decoding them.
    pub fn ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.rows.keys().map(|(_, id)| id.as_str())
    }

    /// The archived row of the latest admitted lane that carries retry key `retry_key` (highest lane number).
    pub fn lane_by_key(&self, retry_key: &str) -> Option<Lane> {
        self.rows()
            .filter(|lane| lane.key.as_deref() == Some(retry_key))
            .max_by_key(|lane| lane_seq(&lane.id))
    }

    /// Whether the file is past `compact_above` and past twice the size the last fold left, with no fold
    /// queued. 0 never folds.
    pub fn fold_due(&self, compact_above: u64) -> bool {
        let state = lock(&self.shared);
        compact_above != 0
            && !state.archive_fold_queued
            && state.archive_landed > compact_above.max(state.archive_folded.saturating_mul(2))
    }

    /// Queues a fold of the file to the latest row of each lane still fresh under `keep_secs`
    /// (`lanes.keepResultDays`). The rows it drops leave `rows` now; each row is decoded once to test its
    /// freshness. Rows this build cannot decode are copied through.
    pub fn fold(&mut self, keep_secs: u64, now: SystemTime) {
        let mut kept = BTreeMap::new();
        self.rows.retain(|key, row| match Lane::decode(row) {
            Some(lane) if result_fresh(&lane, now, keep_secs) => {
                kept.insert(key.clone(), ArchivedRow::from_lane(&lane));
                true
            }
            _ => false,
        });
        self.decoded = kept;
        lock(&self.shared).archive_fold_queued = true;
        let path = archive_path(&self.store);
        let shared = Arc::clone(&self.shared);
        let _ = orch_writer().submit(move || {
            let outcome = fold_file(&path, keep_secs, now);
            let mut state = lock(&shared);
            state.archive_fold_queued = false;
            match outcome {
                Ok(Some(size)) => {
                    state.archive_landed = size;
                    state.archive_folded = size;
                }
                Ok(None) => {}
                Err(message) => eprintln!("frank-daemon: cannot fold the lane archive: {message}"),
            }
        });
    }
}

/// The archive append job. Writes the stranded rows and `new` as one write, the stranded ones first;
/// a row `new` also names is written once, from `new`. A failure keeps every row for the next append.
fn append_job(store: &Path, shared: &SharedRows, new: Vec<(String, String)>) -> Result<(), String> {
    let stranded = lock(shared).stranded.clone();
    let mut retry: Vec<(String, String)> = stranded
        .into_iter()
        .filter(|(id, _)| !new.iter().any(|(new_id, _)| new_id == id))
        .collect();
    retry.extend(new);
    let mut body = String::new();
    for (_, line) in &retry {
        body.push_str(line);
        body.push('\n');
    }
    let outcome = write_archive(store, body);
    let landed = fs::metadata(archive_path(store)).map_or(0, |meta| meta.len());
    let mut state = lock(shared);
    state.archive_landed = landed;
    match outcome {
        Ok(()) => {
            if !state.stranded.is_empty() {
                state.stranded.clear();
                state.stranded_epoch += 1;
            }
            Ok(())
        }
        Err(message) => {
            state.stranded = retry;
            state.stranded_epoch += 1;
            Err(message)
        }
    }
}

/// Appends `body` to the archive file and syncs it. A torn tail gets a newline first, so the torn row
/// stays one line of its own and the first appended row is not glued onto it.
fn write_archive(store: &Path, mut body: String) -> Result<(), String> {
    if body.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(store).map_err(|err| err.to_string())?;
    let path = archive_path(store);
    if Archive::torn_tail(&path).map_err(|err| err.to_string())? {
        body.insert(0, '\n');
    }
    let created = !path.exists();
    // Synced before the caller drops these lanes from lanes.tsv, so a crash cannot lose both copies.
    // A new file also syncs its directory entry, or a power loss can drop the file after lanes.tsv folds.
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|err| err.to_string())?;
    file.write_all(body.as_bytes()).map_err(|err| err.to_string())?;
    file.sync_data().map_err(|err| err.to_string())?;
    if created {
        fs::File::open(store)
            .and_then(|dir| dir.sync_all())
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

/// The archive fold job: rewrites the file to its fresh latest rows. `None` when there is no file.
fn fold_file(path: &Path, keep_secs: u64, now: SystemTime) -> Result<Option<u64>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    let text = String::from_utf8_lossy(&bytes);
    let (order, latest, unread, _) = latest_rows(path, &text);
    let fresh: Vec<String> = order
        .into_iter()
        .filter(|id| {
            latest
                .get(id)
                .is_some_and(|lane| result_fresh(lane, now, keep_secs))
        })
        .collect();
    let body = compact_body(&fresh, &latest, &unread);
    frank_fs::durable_write::atomic_replace(path, body.as_bytes()).map_err(|err| err.to_string())?;
    Ok(Some(fs::metadata(path).map_or(0, |meta| meta.len())))
}
