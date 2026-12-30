//! The journal of one lane's job table. A daemon writes one file per lane, so a job or ask answer
//! the lane started outlives the process that started it: the next process reads the table back and
//! re-adopts each entry. The first line is the id counter; later lines are entries still in the
//! registry and answer lines.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use frank_fs::durable_write::durable_write;
use frank_proc::process_groups::{Pgid, kill_group, start_time};
use serde::{Deserialize, Serialize};

use super::run::{exit_path, read_exit, record_exit};
use super::{End, ServiceMode, queue_unlink, unlink};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Record {
    pub(super) id: String,
    pub(super) command: String,
    /// The command as the agent wrote it, before the rewrites. `None` for a line written before this
    /// field existed, whose `command` is the only text it has.
    #[serde(default)]
    pub(super) raw_command: Option<String>,
    /// The group id, which is the leader's pid.
    pub(super) pgid: u32,
    /// The leader's start time as the OS reported it; `None` when the platform gave none.
    pub(super) leader_start: Option<u64>,
    pub(super) started_unix_ms: u64,
    pub(super) timeout_ms: Option<u64>,
    /// The capture file; the exit file is this path with `.exit` appended.
    pub(super) output: PathBuf,
    pub(super) service: Option<ServiceMode>,
    /// How the job settled. Written by its settle, so it is on disk before the completion is visible.
    /// `None` while the job runs, and for a line written before the settle.
    pub(super) end: Option<EndRecord>,
    /// Whether a settled job's completion has reached the model, so a reload does not send it again.
    /// A journal written before this field existed reads as not reported.
    #[serde(default)]
    pub(super) reported: bool,
    /// The id of the session that started the job. A line written before this field existed, or an
    /// entry whose session is not known, belongs to the session the registry holds now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) session: Option<String>,
    /// Whether the job runs without a `bash.maxJobs` slot. A line written before this field existed
    /// is a counted job.
    #[serde(default)]
    pub(super) uncounted: bool,
    /// Whether the job runs under a pseudo-terminal, which closes with the process that started it. A
    /// line written before this field existed has none.
    #[serde(default)]
    pub(super) pty: bool,
    /// Whether the call that started the job asked for a quiet reply. A line written before this field
    /// existed did not.
    #[serde(default)]
    pub(super) suppress: bool,
    /// The agent folder of the daemon that started the job. A daemon ends only groups whose record
    /// names its own agent folder. A line written before this field existed has none, and is taken
    /// as this folder's only while its capture lies under this agent folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) owner: Option<PathBuf>,
}

/// A settled job's end as the journal writes it: `{"kind": "exited", "code": N}`, or `timedOut`,
/// `cancelled` or `cut` in place of `exited`. A signalled end keeps the `exited` kind with
/// `signalled: true`, so a journal from before the flag existed still reads as a plain exit.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(super) enum EndRecord {
    Exited {
        code: i32,
        /// Absent in a journal from before it was recorded, and for a command that exited.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        signalled: bool,
    },
    TimedOut { code: i32 },
    Cancelled { code: i32 },
    Cut { code: i32 },
}

impl From<End> for EndRecord {
    fn from(end: End) -> Self {
        match end {
            End::Exited(code) => EndRecord::Exited { code, signalled: false },
            End::Signalled(code) => EndRecord::Exited { code, signalled: true },
            End::TimedOut(code) => EndRecord::TimedOut { code },
            End::Cancelled(code) => EndRecord::Cancelled { code },
            End::Cut(code) => EndRecord::Cut { code },
        }
    }
}

impl From<EndRecord> for End {
    fn from(end: EndRecord) -> Self {
        match end {
            EndRecord::Exited { code, signalled: false } => End::Exited(code),
            EndRecord::Exited { code, signalled: true } => End::Signalled(code),
            EndRecord::TimedOut { code } => End::TimedOut(code),
            EndRecord::Cancelled { code } => End::Cancelled(code),
            EndRecord::Cut { code } => End::Cut(code),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    next_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AnswerRecord {
    pub(super) ask: String,
    pub(super) body: String,
}

#[derive(Deserialize)]
struct AnswerLine {
    answer: AnswerRecord,
}

#[derive(Serialize)]
struct AnswerLineRef<'a> {
    answer: &'a AnswerRecord,
}

pub(super) struct Journal {
    pub(super) next_id: u64,
    pub(super) records: Vec<Record>,
    pub(super) answers: Vec<AnswerRecord>,
}

/// Reads a journal. A missing file is an empty table. A file that cannot be read, or a line that is
/// not what the journal writes, is reported and skipped, so the lane starts with what parses.
pub(super) fn load(path: &Path) -> Journal {
    let mut journal = Journal {
        next_id: 0,
        records: Vec::new(),
        answers: Vec::new(),
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return journal,
        Err(error) => {
            eprintln!(
                "frank: the jobs journal {} cannot be read; its jobs are not re-adopted: {error}",
                path.display()
            );
            return journal;
        }
    };
    for (index, line) in text.lines().enumerate() {
        if index == 0 {
            match serde_json::from_str::<Header>(line) {
                Ok(header) => journal.next_id = header.next_id,
                Err(error) => eprintln!(
                    "frank: the jobs journal {} has no id counter: {error}",
                    path.display()
                ),
            }
            continue;
        }
        match serde_json::from_str::<Record>(line) {
            Ok(record) => journal.records.push(record),
            Err(record_error) => match serde_json::from_str::<AnswerLine>(line) {
                Ok(answer_line) => journal.answers.push(answer_line.answer),
                Err(_) => eprintln!(
                    "frank: a line of the jobs journal {} is not a job and is skipped: {record_error}",
                    path.display()
                ),
            },
        }
    }
    journal
}

/// The journal of one registry. A writer thread exists only while there is something to write:
/// `submit` starts one when none runs, and it exits once the queue is empty. It writes the newest
/// submitted state, so a burst of changes costs one write and the last submit is the state left on
/// disk. No caller waits for the fsync, unless the OS refuses a thread and `submit` writes in place.
pub(super) struct JournalWriter {
    path: PathBuf,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Slot>,
    /// Signalled when a writer thread has drained the queue, for `flush`.
    written: Condvar,
}

#[derive(Default)]
struct Slot {
    pending: Option<Snapshot>,
    /// Whether a writer thread runs. `submit` sets it and the thread clears it, both under the slot
    /// lock, the thread in the same critical section where it finds `pending` empty.
    writing: bool,
    /// The newest writer thread, which `finish` joins.
    thread: Option<JoinHandle<()>>,
}

struct Snapshot {
    next_id: u64,
    records: Vec<Record>,
    answers: Vec<AnswerRecord>,
}

/// Every writer this process has made, so a flush reaches each registry however it is held.
static WRITERS: Mutex<Vec<Weak<Shared>>> = Mutex::new(Vec::new());

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Blocks until every snapshot submitted so far is on disk. With nothing submitted the wait
    /// ends at once.
    fn flush(&self) {
        let mut slot = self.lock();
        while slot.pending.is_some() || slot.writing {
            slot = self
                .written
                .wait(slot)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl JournalWriter {
    pub(super) fn new(path: PathBuf) -> Self {
        let shared = Arc::new(Shared::default());
        {
            let mut writers = WRITERS.lock().unwrap_or_else(PoisonError::into_inner);
            writers.retain(|writer| writer.strong_count() > 0);
            writers.push(Arc::downgrade(&shared));
        }
        Self { path, shared }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Queues the journal's state, replacing any snapshot not yet written, and starts a writer
    /// thread when none runs. When the OS refuses one, the snapshot is written here, under the slot
    /// lock.
    pub(super) fn submit(&self, next_id: u64, records: Vec<Record>, answers: Vec<AnswerRecord>) {
        let mut slot = self.shared.lock();
        slot.pending = Some(Snapshot {
            next_id,
            records,
            answers,
        });
        if slot.writing {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let path = self.path.clone();
        match std::thread::Builder::new()
            .name("jobs-journal".to_owned())
            .spawn(move || write_pending(&path, &shared))
        {
            Ok(thread) => {
                slot.writing = true;
                slot.thread = Some(thread);
            }
            Err(_) => {
                if let Some(snapshot) = slot.pending.take() {
                    write_snapshot(&self.path, &snapshot);
                }
            }
        }
    }

    /// Waits for the writer thread, if any, to write what is queued and exit. A later call does
    /// nothing.
    pub(super) fn finish(&mut self) {
        // Taken in its own statement: the thread needs the slot lock to drain the queue.
        let thread = self.shared.lock().thread.take();
        let Some(thread) = thread else {
            return;
        };
        if thread.join().is_err() {
            eprintln!(
                "frank-coding: the jobs journal writer for {} panicked",
                self.path.display()
            );
        }
    }
}

impl Drop for JournalWriter {
    fn drop(&mut self) {
        self.finish();
    }
}

fn write_pending(path: &Path, shared: &Shared) {
    loop {
        let snapshot = {
            let mut slot = shared.lock();
            let Some(snapshot) = slot.pending.take() else {
                slot.writing = false;
                shared.written.notify_all();
                return;
            };
            snapshot
        };
        write_snapshot(path, &snapshot);
    }
}

fn write_snapshot(path: &Path, snapshot: &Snapshot) {
    if let Err(error) = write(path, snapshot.next_id, &snapshot.records, &snapshot.answers) {
        eprintln!("frank-coding: the jobs journal cannot be written: {error:#}");
    }
}

/// Blocks until every journal this process writes is on disk and every queued file removal is done. A daemon that leaves by `exit` or
/// `exec` runs no destructor, so it calls this first; it reaches every registry, lanes and chats
/// held by a running turn alike.
pub(super) fn flush_all() {
    let writers: Vec<Arc<Shared>> = WRITERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    for writer in writers {
        writer.flush();
    }
    unlink::flush();
}

/// Writes the journal: the id counter, then one line per record, then the answer lines.
pub(super) fn write(
    path: &Path,
    next_id: u64,
    records: &[Record],
    answers: &[AnswerRecord],
) -> Result<()> {
    let mut text = serde_json::to_string(&Header { next_id })?;
    text.push('\n');
    for record in records {
        text.push_str(&serde_json::to_string(record)?);
        text.push('\n');
    }
    for answer in answers {
        text.push_str(&serde_json::to_string(&AnswerLineRef { answer })?);
        text.push('\n');
    }
    durable_write(path, text.as_bytes())
}

/// Whether a journal holds an answer the transcript does not have yet. Such a journal is kept, so a
/// daemon start does not discard it.
pub fn journal_holds_answers(path: &Path) -> bool {
    !load(path).answers.is_empty()
}

/// The session ids the records of a journal name, the sessions that started its jobs. A record with
/// no session names none.
pub fn journal_session_ids(path: &Path) -> Vec<String> {
    load(path)
        .records
        .into_iter()
        .filter_map(|record| record.session)
        .collect()
}

/// How long a settled job's capture is kept after the journal that named it is discarded.
const CAPTURE_KEEP_SECS: u64 = 24 * 60 * 60;

/// Ends a journal. A group its file records as running is killed only while the record names this
/// agent folder as its owner and its leader is still the process the record names, so another agent
/// folder's job is never signalled and a reused pid is never signalled, and each group killed is
/// logged on stderr, since nothing else reports that a job died. A record whose capture is kept
/// stays in the journal, which is rewritten with those records only so a later discard revisits it; with no
/// record kept, the journal is removed. A removal that fails is left behind: nothing can act on it
/// here, and a leftover file costs only disk space.
pub fn discard_journal(path: &Path, agent_dir: &Path) {
    discard_journal_sparing(path, &[], agent_dir);
}

/// `discard_journal`, except the records whose group id is in `spared`: a kept journal holds those
/// jobs, so their groups and captures are left as they are.
pub fn discard_journal_sparing(path: &Path, spared: &[i32], agent_dir: &Path) {
    let journal = load(path);
    let kept = end_jobs(path, journal.records, spared, agent_dir);
    if kept.is_empty() {
        let _ = std::fs::remove_file(path);
    } else if let Err(error) = write(path, journal.next_id, &kept, &[]) {
        eprintln!(
            "frank: the jobs journal {} cannot be rewritten: {error:#}",
            path.display()
        );
    }
}

/// Ends the jobs a journal names, as `discard_journal` does, and keeps its ask answers: the file is
/// rewritten with the kept records and the answer lines, or removed when it holds neither.
pub fn discard_jobs_keep_answers(path: &Path, agent_dir: &Path) {
    discard_jobs_keep_answers_sparing(path, &[], agent_dir);
}

/// `discard_jobs_keep_answers`, except the records whose group id is in `spared`, as
/// `discard_journal_sparing` does.
pub fn discard_jobs_keep_answers_sparing(path: &Path, spared: &[i32], agent_dir: &Path) {
    let journal = load(path);
    let kept = end_jobs(path, journal.records, spared, agent_dir);
    if kept.is_empty() && journal.answers.is_empty() {
        let _ = std::fs::remove_file(path);
    } else if let Err(error) = write(path, journal.next_id, &kept, &journal.answers) {
        eprintln!(
            "frank: the jobs journal {} cannot be rewritten: {error:#}",
            path.display()
        );
    }
}

/// Kills the groups of the records still running, then removes each other record's capture and exit
/// file. A job that wrote no exit file and was still running keeps its capture, and a capture younger
/// than 24 hours keeps its capture and exit file. The records whose capture stays are returned so the
/// caller writes them back into the journal. A persist record is returned whole and never killed or
/// deleted: its service outlives the registry that journaled it.
fn end_jobs(path: &Path, records: Vec<Record>, spared: &[i32], agent_dir: &Path) -> Vec<Record> {
    let mut kept = Vec::new();
    for record in records
        .into_iter()
        .filter(|record| !spared.contains(&(record.pgid as i32)))
    {
        if record.service == Some(ServiceMode::Persist) {
            kept.push(record);
            continue;
        }
        if !owned_by(&record, agent_dir) {
            // Another agent folder's daemon started this job. This folder's copy of the journal
            // drops the record, so the notice shows once, and neither the group nor its capture
            // is touched.
            eprintln!(
                "frank: leaving job group {} from journal {} alone: another agent folder started it",
                record.pgid,
                path.display()
            );
            continue;
        }
        let running = read_exit(&record.output).is_none();
        let same_leader = record
            .leader_start
            .is_some_and(|start| start_time(record.pgid as i32) == Some(start));
        let alive = running && same_leader;
        if alive {
            eprintln!(
                "frank: killing job group {} from journal {}: no daemon resumes it",
                record.pgid,
                path.display()
            );
            if let Some(group) = Pgid::new(record.pgid) {
                kill_group(group);
            }
        }
        let fresh = std::fs::metadata(&record.output)
            .ok()
            .and_then(|m| m.modified().ok())
            .is_some_and(|mtime| {
                SystemTime::now()
                    .duration_since(mtime)
                    .unwrap_or(Duration::ZERO)
                    < Duration::from_secs(CAPTURE_KEEP_SECS)
            });
        if std::fs::metadata(&record.output).is_ok() && (alive || fresh) {
            kept.push(record);
        } else {
            queue_unlink(exit_path(&record.output));
            queue_unlink(record.output);
        }
    }
    kept
}

/// Whether `record` names a job that the daemon whose agent folder is `agent_dir` started: its
/// owner is that folder, or, for a record written before `owner` existed, its capture lies under
/// it.
pub(super) fn owned_by(record: &Record, agent_dir: &Path) -> bool {
    match &record.owner {
        Some(owner) => same_dir(owner, agent_dir),
        None => {
            match (std::fs::canonicalize(&record.output), std::fs::canonicalize(agent_dir)) {
                (Ok(capture), Ok(dir)) => capture.starts_with(dir),
                _ => false,
            }
        }
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b
        || match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// The group id of every record a journal file holds.
pub fn job_pgids(path: &Path) -> Vec<i32> {
    load(path).records.iter().map(|record| record.pgid as i32).collect()
}

/// Whether a journal holds a job still running, by the test `discard_journal` kills by: a record with
/// no exit file whose group leader is still the process the record names. A journal that cannot be read
/// holds none.
pub fn has_running_job(path: &Path, agent_dir: &Path) -> bool {
    load(path)
        .records
        .iter()
        .any(|record| owned_by(record, agent_dir) && leader_runs(record))
}

/// Whether a record has no exit file and its group leader is still the process it names.
fn leader_runs(record: &Record) -> bool {
    read_exit(&record.output).is_none()
        && record
            .leader_start
            .is_some_and(|start| start_time(record.pgid as i32) == Some(start))
}

/// A running `persist` service a journal names, for a caller that does not hold its registry.
pub struct PersistService {
    /// The lane or chat session that started it: its journal's file name.
    pub owner: String,
    pub name: String,
    pub pgid: u32,
    pub command: String,
}

impl PersistService {
    /// Kills the service's process group, as `write proc://<name>/kill` does.
    pub fn stop(&self) {
        if let Some(group) = Pgid::new(self.pgid) {
            kill_group(group);
        }
    }
}

/// The running `persist` services of every journal under `dir`, also of a lane or session that has
/// ended: its journal keeps the record.
pub fn persist_services(dir: &Path) -> Vec<PersistService> {
    journal_paths(dir)
        .into_iter()
        .flat_map(|path| {
            let owner = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default();
            load(&path)
                .records
                .into_iter()
                .filter(|record| {
                    record.service == Some(ServiceMode::Persist) && leader_runs(record)
                })
                .map(move |record| PersistService {
                    owner: owner.clone(),
                    name: record.id,
                    pgid: record.pgid,
                    command: record.command,
                })
        })
        .collect()
}

/// The group id of every job whose leader the next image waits itself: a record with no end and no exit
/// file. Its adoption reads the leader's real exit with `waitpid`, so the leader must stay with the process
/// that re-adopts it. A settled job's leader is not in this list, since nothing reads it again. A
/// persist record whose leader is no longer a live waitable process is excluded too: nothing will
/// wait it again, so the child reaper must be free to reap it instead of skipping a zombie forever.
pub fn waited_job_pgids(dir: &Path) -> Vec<i32> {
    journal_records(dir)
        .filter(is_waited)
        .map(|record| record.pgid as i32)
        .collect()
}

/// Whether `waited_job_pgids` lists this record. For a dead persist leader it first writes the exit
/// file from the zombie's status, then answers false.
fn is_waited(record: &Record) -> bool {
    if record.end.is_some() || read_exit(&record.output).is_some() {
        return false;
    }
    if !dead_persist_leader(record) {
        return true;
    }
    // A dead-persist zombie's status is still readable here; capture it in its exit file before the
    // record is dropped from the waited list, so the next adoption settles it signalled or exited as
    // it truly ended. Runs once: the capture above is what excludes it after.
    if let Some((code, normal)) = leader_exited_code(record.pgid as i32)
        && read_exit(&record.output).is_none()
    {
        record_exit(&record.output, code, normal);
    }
    false
}

/// The group id of every entry in every journal under `dir`, so the group reaper leaves those
/// groups alone: their lanes may be re-adopted. A directory that does not exist holds none. A
/// persist record whose leader has died is kept here, so the child reaper iterates it and the
/// group reaper protects its record until its zombie is reaped (with `waited_job_pgids` above
/// having captured its exit status before dropping it from its own projection).
pub fn journal_pgids(dir: &Path) -> Vec<i32> {
    journal_records(dir).map(|record| record.pgid as i32).collect()
}

/// `journal_pgids` and `waited_job_pgids`, in that order, from one read of the journals under `dir`,
/// so both lists name the same records and each file is opened once.
pub fn journal_and_waited_pgids(dir: &Path) -> (Vec<i32>, Vec<i32>) {
    let mut all = Vec::new();
    let mut waited = Vec::new();
    for record in journal_records(dir) {
        let pgid = record.pgid as i32;
        all.push(pgid);
        if is_waited(&record) {
            waited.push(pgid);
        }
    }
    (all, waited)
}

/// Whether a persist record's leader is no longer a live waitable process. `waitid(WNOWAIT)`
/// reports a zombie leader that is still our child without reaping it; with a recorded start, a
/// leader whose start no longer matches is gone or reused. With neither proof, the leader reads
/// as running, as `has_running_job` treats it. Non-persist records are never dead by this test.
fn dead_persist_leader(record: &Record) -> bool {
    if record.service != Some(ServiceMode::Persist) {
        return false;
    }
    let pid = record.pgid as i32;
    if leader_exited_code(pid).is_some() {
        return true;
    }
    record
        .leader_start
        .is_some_and(|start| start_time(pid) != Some(start))
}

/// This process's zombie child's `(code, normal)` from `waitid(WNOWAIT|WNOHANG)`, or `None` when it
/// has not exited (or is not our child). `CLD_EXITED` maps to `si_status` as the exit code; a
/// signalled end maps to `128 + si_status` (the signal), mirroring `frank_machine::exit_code`.
fn leader_exited_code(pid: i32) -> Option<(i32, bool)> {
    if pid <= 0 {
        return None;
    }
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid writes only the `siginfo_t` it is given and reads no other memory.
    let answer = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if answer != 0 {
        return None;
    }
    // SAFETY: waitid filled the structure when it returned 0.
    let info = unsafe { info.assume_init() };
    // SAFETY: reads the pid field of the structure waitid filled.
    if unsafe { info.si_pid() } != pid {
        return None;
    }
    // SAFETY: reads the fields of the structure waitid filled. `si_code` is `CLD_EXITED` for a
    // normal exit, else the signal that ended it; `si_status` is the exit code or that signal.
    let (si_code, si_status) = unsafe { (info.si_code, info.si_status()) };
    if si_code == libc::CLD_EXITED {
        Some((si_status, true))
    } else {
        Some((128 + si_status, false))
    }
}

fn journal_records(dir: &Path) -> impl Iterator<Item = Record> {
    journal_paths(dir)
        .into_iter()
        .flat_map(|path| load(&path).records)
}

fn journal_paths(dir: &Path) -> Vec<PathBuf> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            eprintln!(
                "frank: the jobs journal directory {} cannot be read; its groups may be reaped: {error}",
                dir.display()
            );
            return Vec::new();
        }
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect()
}
