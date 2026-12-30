use super::*;

use std::sync::atomic::AtomicUsize;

use frank_proc::process_groups::{process_alive, term_group};

mod capture;
mod capture_tail;
mod task;

use capture::create_capture;
use capture_tail::Tail;
pub(crate) use task::{start_result, start_text};

/// The live `Reservation`s of this process, across every registry, so a handover can wait for the
/// starts whose entries are not journaled yet.
static STARTS_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

const SETTLE_STARTS_MAX_SECS: u64 = 10;
const SETTLE_STARTS_POLL_MS: u64 = 10;
/// How long a handover waits for starts in flight before it goes on without them.
const SETTLE_STARTS_MAX: Duration = Duration::from_secs(SETTLE_STARTS_MAX_SECS);

/// Every registry of this process that has started a `pty: true` command, so `settle_for_exec`
/// reaches each one, lanes and chats held by a running turn alike.
static PTY_REGISTRIES: Mutex<Vec<Weak<Jobs>>> = Mutex::new(Vec::new());

fn pty_registries() -> MutexGuard<'static, Vec<Weak<Jobs>>> {
    PTY_REGISTRIES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The registry of background jobs. Every method takes the lock for one step, so a job's state
/// is read and changed in one place.
pub struct Jobs {
    state: Mutex<State>,
    /// Lets a job's supervisor record its end under the same registry that started it.
    this: Weak<Jobs>,
    /// Bumped once per settle, after the state lock is released, so a waiter sees every job end.
    settles: watch::Sender<u64>,
}

struct State {
    entries: BTreeMap<String, Entry>,
    /// Ids of starts whose process is being spawned off the lock, each with whether it is uncounted.
    /// Each holds its name, and a job slot unless it is uncounted.
    reserved: BTreeMap<String, bool>,
    answers: Vec<journal::AnswerRecord>,
    next_id: u64,
    config: JobsConfig,
    /// The journal the entries are written to, for a lane whose jobs outlive its process.
    journal: Option<journal::JournalWriter>,
    /// Set when a drain released jobs it did not owe; Drop spares them and the journal.
    released_unowed: bool,
    /// The session the chat holding this registry runs now. Delivery takes only the entries of this
    /// session; the others keep running and wait for their session to be opened again.
    session: Option<String>,
}

struct Entry {
    command: String,
    /// The command as the agent wrote it, before the rewrites: the key a restart matches a cut call by.
    raw_command: String,
    output_path: PathBuf,
    /// A job run by a closure on this process's local set rather than a shell command. It has no
    /// process, no exit file and no journal line: a reload cannot adopt it, so it dies with the
    /// process that started it.
    task: bool,
    /// The group leader's pid, which is the group id. 0 for a task, which has no process.
    pid: u32,
    /// The leader's start time as the OS reports it, which tells the leader apart from a reused pid.
    leader_start: Option<u64>,
    started_unix_ms: u64,
    timeout_ms: Option<u64>,
    started: Instant,
    cancel: CancellationToken,
    phase: Phase,
    /// Set by `disown`: no completion is owed for the job. The journal keeps it as `reported`.
    unclaimed: bool,
    /// The command has ended and the supervisor is reading its capture, before the entry settles.
    /// Such a job still owes its completion, which a turn boundary waits for (`reads_landed`).
    exited: bool,
    /// A named service's lifecycle and stdin; `None` for a background job.
    service: Option<Service>,
    /// The session that started the job; `None` for an entry whose session is not known, which
    /// belongs to the registry's current session.
    session: Option<String>,
    /// Holds no `bash.maxJobs` slot. See `JobRequest::uncounted`.
    uncounted: bool,
    /// Runs under a pseudo-terminal, which this process holds and no other can take over.
    pty: bool,
    /// A `pty` command whose terminal goes with the process that held it: `cut_ptys` ended it before
    /// an exec, or it was adopted with no end recorded. Its settle is `End::Cut`.
    cut: bool,
    /// The call that started the job asked for a quiet reply. See `JobRequest::suppress`.
    suppress: bool,
}

struct Service {
    mode: ServiceMode,
    /// The child's stdin, for `write proc://<name>`. Shared so a write takes it out from under the
    /// registry lock before it waits on the pipe. `None` for a service re-adopted after a restart.
    stdin: Option<Arc<tokio::sync::Mutex<ChildStdin>>>,
    /// Releases the running service's group so a `persist` service outlives this process, and
    /// re-tracks it on a switch back to `session`. `None` for a service whose leader has already ended.
    release: Option<GroupRelease>,
}

enum Phase {
    Running,
    Settled(Settled),
}

struct Settled {
    end: End,
    wall_secs: f64,
    reported: bool,
    /// Taken into a notice the transcript does not hold yet, so the journal still reads it
    /// unreported: a daemon that dies now tells it again.
    unsaved: bool,
    /// The reply's output as the supervisor built it, taken once by the bash call. `None` for a job
    /// that no bash call waits on.
    output: Option<Result<Output, anyhow::Error>>,
    /// The tool result a task produced, taken once by the call that waited on it. `None` for a shell
    /// job, and for a task whose call had already returned when it settled.
    task_reply: Option<AgentToolResult>,
    /// The capture as a reply carries it, read off the loop before the job reads as settled.
    /// `None` only for a job adopted already ended, until its read on the blocking pool lands.
    tail: Option<Tail>,
}

#[derive(Clone, Copy)]
pub(super) enum End {
    Exited(i32),
    TimedOut(i32),
    Cancelled(i32),
    /// A signal ended the shell, so the command did not finish; the code is `128 + signal`.
    Signalled(i32),
    /// A `pty: true` command that ended with the process that held its terminal. It reads as
    /// cancelled everywhere but in the answer to its call, which says what cut it.
    Cut(i32),
}

impl End {
    /// The end of a shell nothing here stopped. `normal` is false for a signalled shell and for
    /// one whose end is unknown (code -1).
    pub(super) fn of_shell(code: i32, normal: bool) -> Self {
        if !normal && code > 128 {
            End::Signalled(code)
        } else {
            End::Exited(code)
        }
    }

    fn code(self) -> i32 {
        match self {
            End::Exited(code)
            | End::TimedOut(code)
            | End::Cancelled(code)
            | End::Signalled(code)
            | End::Cut(code) => code,
        }
    }

    fn cancelled(self) -> bool {
        matches!(self, End::Cancelled(_) | End::Cut(_))
    }

    fn signalled(self) -> bool {
        matches!(self, End::Signalled(_))
    }
}

impl Entry {
    fn settled(&self) -> Option<&Settled> {
        match &self.phase { Phase::Running => None, Phase::Settled(s) => Some(s) }
    }

    fn wall_secs(&self) -> f64 {
        match &self.phase {
            Phase::Running => self.started.elapsed().as_secs_f64(),
            Phase::Settled(settled) => settled.wall_secs,
        }
    }

    /// The journal line for this entry, or `None` for a task: a task runs in the process that
    /// started it, so a reload has nothing to adopt and no exit file to read.
    fn record(&self, id: &str, owner: &Path) -> Option<journal::Record> {
        if self.task {
            return None;
        }
        Some(journal::Record {
            id: id.to_owned(),
            command: self.command.clone(),
            raw_command: Some(self.raw_command.clone()),
            pgid: self.pid,
            leader_start: self.leader_start,
            started_unix_ms: self.started_unix_ms,
            timeout_ms: self.timeout_ms,
            output: self.output_path.clone(),
            service: self.service.as_ref().map(|service| service.mode),
            end: self.settled().map(|settled| settled.end.into()),
            reported: self.unclaimed || self.settled().is_some_and(|settled| settled.reported && !settled.unsaved),
            session: self.session.clone(),
            uncounted: self.uncounted,
            pty: self.pty,
            suppress: self.suppress,
            owner: Some(owner.to_path_buf()),
        })
    }
}

/// Whether `entry` belongs to the session `current` names: its own session, or, for an entry whose
/// session is not known, the current one.
fn belongs_here(current: Option<&str>, entry: &Entry) -> bool {
    entry.session.as_deref().is_none_or(|session| Some(session) == current)
}

impl State {
    /// Entries oldest first, so listings, drains and the newest-job default follow start order.
    /// Ids are strings, which sort `job-10` before `job-2`, so the order comes from `started`.
    fn ordered(&self) -> Vec<(&String, &Entry)> {
        let mut entries: Vec<_> = self.entries.iter().collect();
        entries.sort_by_key(|(_, entry)| entry.started);
        entries
    }

    fn entry(&self, id: &str) -> Result<&Entry> {
        self.entries.get(id).ok_or_else(|| {
            let known: Vec<&str> = self.ordered().into_iter().map(|(id, _)| id.as_str()).collect();
            unknown_job(id, &known)
        })
    }

    /// Drops reported entries once the map holds `max_jobs` entries, and queues the removal of
    /// their files. One whose notice is not saved yet stays.
    fn prune(&mut self) {
        if self.entries.len() < self.config.max_jobs {
            return;
        }
        let reported: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry.settled(), Some(Settled { reported: true, unsaved: false, .. })))
            .map(|(id, _)| id.clone())
            .collect();
        for entry in reported.iter().filter_map(|id| self.entries.get(id)) {
            remove_run_files(entry);
            discard_untaken(entry);
        }
        self.write_journal(&reported);
        for id in &reported {
            self.entries.remove(id);
        }
    }

    /// Whether `max_jobs` jobs are running or starting. A settled job holds no slot, reported or not,
    /// and neither does an uncounted one.
    fn full(&self) -> bool {
        let running = self.entries.values().filter(|e| e.settled().is_none() && !e.uncounted).count();
        let starting = self.reserved.values().filter(|uncounted| !**uncounted).count();
        running + starting >= self.config.max_jobs
    }

    /// Whether an entry or a start in flight already has this id.
    fn holds(&self, id: &str) -> bool {
        self.entries.contains_key(id) || self.reserved.contains_key(id)
    }

    /// The journal records of the entries this registry holds, except those `leaving` names.
    fn records(&self, leaving: &[String]) -> Vec<journal::Record> {
        self.entries
            .iter()
            .filter(|(id, _)| !leaving.contains(id))
            .filter_map(|(id, entry)| entry.record(id, &self.config.owner))
            .collect()
    }

    /// Queues the journal write (on the journal's thread); `leaving` entries are journaled out first.
    fn write_journal(&self, leaving: &[String]) {
        let Some(writer) = &self.journal else {
            return;
        };
        writer.submit(self.next_id, self.records(leaving), self.answers.clone());
    }
}

/// One count in `STARTS_IN_FLIGHT`, held until it drops.
struct InFlight;

impl InFlight {
    fn new() -> Self {
        STARTS_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        InFlight
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        STARTS_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A capture file the blocking pool created and no reservation has taken yet. A start whose future
/// was dropped during the create never takes it, so the runtime drops it here and the file is
/// queued for removal.
struct Unclaimed {
    created: Option<(PathBuf, File)>,
    /// Dropped after `drop` has queued the removal, so a handover waits for it.
    _in_flight: InFlight,
}

impl Drop for Unclaimed {
    fn drop(&mut self) {
        if let Some((path, _)) = self.created.take() {
            queue_unlink(path);
        }
    }
}

/// A job id, and its slot unless it is uncounted, held while its process starts. Dropped while
/// `held`, which is a start that failed or was cancelled, it frees both and removes the capture file.
struct Reservation<'a> {
    jobs: &'a Jobs,
    id: String,
    /// Empty until `create_file` has made the capture.
    output_path: PathBuf,
    held: bool,
    _in_flight: InFlight,
}

impl Reservation<'_> {
    /// Creates the capture file on the blocking pool, with the registry lock released.
    async fn create_file(&mut self) -> Result<File> {
        let (dir, extension) = {
            let state = self.jobs.lock();
            (
                state.config.capture_dir.clone(),
                state.config.capture_extension.clone(),
            )
        };
        let id = self.id.clone();
        let in_flight = InFlight::new();
        let mut unclaimed = tokio::task::spawn_blocking(move || {
            create_capture(&dir, &extension, &id).map(|created| Unclaimed {
                created: Some(created),
                _in_flight: in_flight,
            })
        })
        .await
        .context("creating the capture file")??;
        let (path, file) = unclaimed
            .created
            .take()
            .context("the capture file was already taken")?;
        self.output_path = path;
        Ok(file)
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.held {
            self.jobs.lock().reserved.remove(&self.id);
            if !self.output_path.as_os_str().is_empty() {
                queue_unlink(std::mem::take(&mut self.output_path));
            }
        }
    }
}

pub(super) fn unknown_job(id: &str, known: &[&str]) -> anyhow::Error {
    if known.is_empty() { anyhow!("no background jobs") }
    else { anyhow!("unknown job {id}; known jobs: {}", known.join(", ")) }
}

fn unix_ms_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis() as u64)
}

impl Jobs {
    pub fn new(config: JobsConfig) -> Arc<Jobs> {
        Arc::new_cyclic(|this| Jobs {
            state: Mutex::new(State {
                entries: BTreeMap::new(),
                reserved: BTreeMap::new(),
                answers: Vec::new(),
                next_id: 0,
                config,
                journal: None,
                released_unowed: false,
                session: None,
            }),
            this: this.clone(),
            settles: watch::channel(0).0,
        })
    }

    /// A registry whose entries are journaled to `journal`. Its table is read back first, and each
    /// journaled entry is re-adopted, so a job started before this process still settles here.
    pub fn with_journal(config: JobsConfig, journal: PathBuf) -> Arc<Jobs> {
        let jobs = Jobs::new(config);
        jobs.adopt_journal(&journal);
        jobs
    }

    /// Journals this registry's entries to `journal` and re-adopts the ones it holds. A registry
    /// that already has a journal keeps it, so a second adoption cannot double an entry - unless
    /// the call names another session's journal, which a session swap is: the entries move to
    /// the new session's file, and the previous file keeps the records and answers the registry held
    /// at the swap, so a restart that discards the old session's journal cannot kill what still runs
    /// for it. The previous file is removed only when it holds neither. The new file's records and
    /// answers are adopted with it, so the chat that adopts it delivers them.
    pub fn adopt_journal(&self, journal: &Path) {
        let mut state = self.lock();
        if let Some(previous) = state.journal.as_ref().map(|writer| writer.path().to_path_buf()) {
            if previous.as_path() == journal {
                return;
            }
            let records = state.records(&[]);
            let answers = std::mem::take(&mut state.answers);
            let loaded = journal::load(journal);
            // Replacing the writer finishes the previous file's queued snapshot before that file is
            // written below.
            state.journal = Some(journal::JournalWriter::new(journal.to_path_buf()));
            state.answers = loaded.answers;
            state.next_id = state.next_id.max(loaded.next_id);
            self.adopt_records(&mut state, loaded.records);
            state.write_journal(&[]);
            if records.is_empty() && answers.is_empty() {
                let _ = std::fs::remove_file(&previous);
            } else if let Err(error) =
                journal::write(&previous, state.next_id, &records, &answers)
            {
                eprintln!("frank-coding: the jobs journal cannot be written: {error:#}");
            }
            return;
        }
        let loaded = journal::load(journal);
        state.journal = Some(journal::JournalWriter::new(journal.to_path_buf()));
        state.next_id = state.next_id.max(loaded.next_id);
        let adopts_nothing =
            loaded.records.is_empty() && loaded.answers.is_empty() && journal.exists();
        state.answers.extend(loaded.answers);
        // An existing journal with no records and no answers adopts nothing, so its file already says
        // what the registry holds. Every lane builds its own registry, so rewriting it here cost a
        // durable write per lane spawn. A missing journal is still created when the registry opens.
        if adopts_nothing {
            return;
        }
        self.adopt_records(&mut state, loaded.records);
        state.write_journal(&[]);
    }

    /// Re-adopts each loaded record the registry does not hold. A held id is the same run only when
    /// its pid and start time match; a settled entry of that run whose record reports it is marked
    /// reported, so its completion is not delivered twice. Another run under a held id is adopted
    /// under a fresh job id.
    fn adopt_records(&self, state: &mut State, records: Vec<journal::Record>) {
        for record in records {
            if !journal::owned_by(&record, &state.config.owner) {
                // This registry's copy of the journal drops a record another agent folder's daemon
                // wrote, so the notice shows once and the job is neither supervised nor ended here.
                eprintln!(
                    "frank: leaving job group {} alone: another agent folder started it",
                    record.pgid
                );
                continue;
            }
            let same_run = state.entries.get(&record.id).is_some_and(|entry| {
                entry.pid == record.pgid && entry.started_unix_ms == record.started_unix_ms
            });
            if same_run {
                if let Some(Phase::Settled(settled)) =
                    state.entries.get_mut(&record.id).map(|entry| &mut entry.phase)
                {
                    settled.reported |= record.reported;
                }
            } else if state.holds(&record.id) {
                let id = next_job_id(state);
                self.adopt(state, journal::Record { id, ..record });
            } else {
                self.adopt(state, record);
            }
        }
        self.read_adopted_tails(state);
    }

    /// Reads the capture of each job adopted already ended, on the blocking pool; each counts as a
    /// settle once its tail is there. With no runtime no serving thread waits, so it reads here.
    fn read_adopted_tails(&self, state: &mut State) {
        let (max_lines, max_bytes) = (state.config.max_lines, state.config.output_max_bytes);
        let bound = state.config.wait_max_secs;
        let unread: Vec<(String, PathBuf)> = state
            .entries
            .iter()
            .filter(|(_, entry)| matches!(entry.settled(), Some(Settled { tail: None, .. })))
            .map(|(id, entry)| (id.clone(), entry.output_path.clone()))
            .collect();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let jobs = self.this.clone();
                handle.spawn(async move {
                    for (id, path) in unread {
                        let tail = Tail::read_off_loop(
                            move || File::open(path),
                            max_lines,
                            max_bytes,
                            bound,
                        )
                        .await;
                        let Some(jobs) = jobs.upgrade() else {
                            return;
                        };
                        if let Some(Phase::Settled(settled)) = jobs
                            .lock()
                            .entries
                            .get_mut(&id)
                            .map(|entry| &mut entry.phase)
                        {
                            settled.tail.get_or_insert(tail);
                        }
                        jobs.settles.send_modify(|generation| *generation += 1);
                    }
                });
            }
            Err(_) => {
                for (id, path) in unread {
                    if let Some(Phase::Settled(settled)) =
                        state.entries.get_mut(&id).map(|entry| &mut entry.phase)
                    {
                        settled.tail = Some(Tail::read(File::open(path), max_lines, max_bytes));
                    }
                }
            }
        }
    }

    /// Rebuilds one journaled entry. A journaled end settles it as recorded. A line with no end,
    /// which a settle never reached, takes the code of its exit file. A leader still running gets a
    /// supervisor, which settles it when the leader ends. A leader gone with no exit file settles
    /// with an unknown code, -1. A `pty` line with neither an end nor an exit file settles as cut:
    /// its terminal closed with the process that held it, and a leader still running is ended here.
    fn adopt(&self, state: &mut State, record: journal::Record) {
        let journal::Record {
            id,
            command,
            raw_command,
            pgid: pid,
            leader_start,
            started_unix_ms,
            timeout_ms,
            output: output_path,
            service: mode,
            end,
            reported,
            session,
            uncounted,
            pty,
            suppress,
            owner: _,
        } = record;
        let elapsed_ms = unix_ms_now().saturating_sub(started_unix_ms);
        let started = Instant::now()
            .checked_sub(Duration::from_millis(elapsed_ms))
            .unwrap_or_else(Instant::now);
        let cancel = CancellationToken::new();
        let exit = job_exit(&output_path, pid, leader_start);
        let cut = pty && end.is_none() && exit.is_none();
        if cut {
            // The supervisor below, when the leader still runs, starts with this and kills the group.
            cancel.cancel();
        }
        // A job whose supervisor wrote its exit file ended when that file was written. Any other job's
        // wall time runs to this reload, as it always has for a job with no exit file.
        let wall_secs = match &exit {
            Some((_, _, ended)) => unix_ms(*ended).saturating_sub(started_unix_ms) as f64 / 1000.0,
            None => elapsed_ms as f64 / 1000.0,
        };
        let settled = |end: End| {
            Phase::Settled(Settled {
                end,
                wall_secs,
                reported,
                unsaved: false,
                output: None,
                task_reply: None,
                tail: None,
            })
        };
        let ended = exit.is_none().then(|| leader_end(pid, leader_start));
        let mut release = None;
        let phase = match (end, exit, ended) {
            (Some(end), _, _) => settled(end.into()),
            (None, Some((code, normal, _)), _) => settled(End::of_shell(code, normal)),
            (None, None, Some(None)) => match Pgid::new(pid) {
                Some(pgid) => {
                    let group = GroupGuard::adopt(pgid);
                    let handle = group.release_handle();
                    if mode == Some(ServiceMode::Persist) {
                        handle.release();
                    }
                    release = Some(handle);
                    let supervisor = Adopted {
                        pid,
                        pgid,
                        leader_start,
                        output: output_path.clone(),
                        cancel: cancel.clone(),
                        deadline: timeout_ms.map(|limit| {
                            Box::pin(sleep(Duration::from_millis(
                                limit.saturating_sub(elapsed_ms),
                            )))
                        }),
                        kill_grace: Duration::from_millis(state.config.kill_grace_ms),
                        poll: Duration::from_millis(state.config.adopted_poll_ms),
                        reap_grace: Duration::from_millis(state.config.adopted_reap_grace_ms),
                        group,
                    };
                    let jobs = self.this.clone();
                    let settle_id = id.clone();
                    let capture = output_path.clone();
                    let (max_lines, max_bytes) =
                        (state.config.max_lines, state.config.output_max_bytes);
                    let bound = state.config.wait_max_secs;
                    tokio::spawn(async move {
                        let end = supervisor.supervise().await;
                        if let Some(jobs) = jobs.upgrade() {
                            jobs.mark_exited(&settle_id);
                        }
                        let tail = Tail::read_off_loop(
                            move || File::open(capture),
                            max_lines,
                            max_bytes,
                            bound,
                        )
                        .await;
                        if let Some(jobs) = jobs.upgrade() {
                            jobs.settle(&settle_id, end, None, None, tail);
                        }
                    });
                    Phase::Running
                }
                None => settled(End::Exited(-1)),
            },
            (None, None, Some(Some((code, normal)))) => {
                // The shell writes its exit file before it ends, so a file written since the read above is the job's code.
                let (code, normal) = job_exit(&output_path, pid, leader_start).map_or_else(
                    || unrecorded_end(pid, leader_start, (code, normal)),
                    |(recorded, recorded_normal, _)| (recorded, recorded_normal),
                );
                if code >= 0 {
                    // Adoption runs under the registry lock. With a runtime the exit file is written on
                    // its blocking pool; with none, no serving thread waits, so it is written here.
                    match tokio::runtime::Handle::try_current() {
                        Ok(handle) => {
                            let path = output_path.clone();
                            handle.spawn_blocking(move || record_exit(&path, code, normal));
                        }
                        Err(_) => record_exit(&output_path, code, normal),
                    }
                }
                settled(if cut { End::Cut(code) } else { End::of_shell(code, normal) })
            }
            _ => settled(End::Exited(-1)),
        };
        let service = mode.map(|mode| Service {
            mode,
            stdin: None,
            release,
        });
        state.entries.insert(
            id,
            Entry {
                // Before `command`, which the next field moves.
                raw_command: raw_command.unwrap_or_else(|| command.clone()),
                command,
                output_path,
                task: false,
                pid,
                leader_start,
                started_unix_ms,
                timeout_ms,
                started,
                cancel,
                phase,
                unclaimed: reported,
                exited: false,
                service,
                session,
                uncounted,
                pty,
                cut,
                suppress,
            },
        );
    }

    /// The registry stays consistent across a panic in another thread, so a poisoned lock is
    /// still used.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn config(&self) -> JobsConfig {
        self.lock().config.clone()
    }

    /// Names the session the chat holding this registry runs now. An entry that does not name its
    /// session yet is stamped with the one it ran under before, so a later switch does not move it.
    pub fn set_session(&self, session: Option<String>) {
        let mut state = self.lock();
        let mut stamped = false;
        if let Some(previous) = state.session.clone() {
            for entry in state.entries.values_mut().filter(|entry| entry.session.is_none()) {
                entry.session = Some(previous.clone());
                stamped = true;
            }
        }
        if state.session == session && !stamped {
            return;
        }
        state.session = session;
        if stamped {
            state.write_journal(&[]);
        }
    }

    /// Whether any job the registry holds, of any session, keeps its chat loaded: a running job or
    /// persistent service, or a settled one whose completion no notice has reported yet. A session
    /// service is bound to its chat and owes none.
    pub fn owes_wake(&self) -> bool {
        self.lock().entries.values().any(|entry| {
            !session_service(entry)
                && match entry.settled() {
                    None => true,
                    Some(settled) => !settled.reported,
                }
        })
    }

    /// Whether `drain_for_notice` would deliver a job now: the first settled, unreported entry of the
    /// current session has its tail read. It is the test `drain` applies, so a `true` here delivers.
    pub fn undelivered_here(&self) -> bool {
        let state = self.lock();
        state
            .ordered()
            .into_iter()
            .map(|(_, entry)| entry)
            .filter(|entry| belongs_here(state.session.as_deref(), entry))
            .find_map(|entry| match entry.settled() {
                Some(settled) if !settled.reported => Some(settled.tail.is_some()),
                _ => None,
            })
            .unwrap_or(false)
    }

    /// A receiver that sees every settle generation; each change means a job settled.
    pub fn settled_watch(&self) -> watch::Receiver<u64> {
        self.settles.subscribe()
    }

    /// A drain that did not owe these jobs is about to drop the registry. Leave every plain
    /// running job and persist service in the journal, and do not kill them on drop. A session
    /// service stays in the map so drop still ends it.
    pub fn release_unowed(&self) {
        let mut state = self.lock();
        let session_services: Vec<String> = state
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry
                    .service
                    .as_ref()
                    .is_some_and(|service| service.mode == ServiceMode::Session)
            })
            .map(|(id, _)| id.clone())
            .collect();
        state.write_journal(&session_services);
        state.released_unowed = true;
    }

    /// Starts the command detached and returns its id. A counted request is refused, without writing a
    /// file or starting a process, when `max_jobs` jobs are running.
    pub async fn start(&self, request: JobRequest) -> Result<String> {
        self.start_cancellable(request, &CancellationToken::new())
            .await
    }

    /// `start` for a call that can be aborted: `cancel` ends the wait for a `lanes.maxToolTrees`
    /// slot. That wait counts against the request's timeout.
    pub async fn start_cancellable(
        &self,
        mut request: JobRequest,
        cancel: &CancellationToken,
    ) -> Result<String> {
        // Before the reservation, so a waiting start holds no job slot and delays no handover.
        let (permit, time_left) = crate::tool_trees::acquire(request.timeout, cancel).await?;
        request.timeout = time_left;
        let mut reservation = {
            let mut state = self.lock();
            let id = next_job_id(&mut state);
            // A bash call that waits on its job is never refused: past the cap the job runs uncounted.
            // Decided under the lock that reserves, so no other start takes the last slot in between.
            request.uncounted |= request.settle.is_some() && state.full();
            request.handover_on_timeout &= !request.uncounted;
            self.reserve(&mut state, id, request.uncounted)?
        };
        let file = reservation.create_file().await?;
        let id = reservation.id.clone();
        self.launch(reservation, file, request, None, permit)
            .await?;
        Ok(id)
    }

    /// Stops a live service of this name and removes its entry, so a start can replace it with a
    /// new spec. A name with no entry is left alone.
    pub async fn replace_service(&self, name: &str) -> Result<()> {
        let existing = self
            .summaries()
            .into_iter()
            .find(|summary| summary.id == name);
        let Some(existing) = existing else {
            return Ok(());
        };
        if existing.kind != Kind::Service {
            bail!("{name} names a background job; pick a different service name");
        }
        self.kill_and_settle(name).await?;
        let Some(entry) = self.claim(name)? else {
            bail!(
                "service {name} did not stop within {}s",
                self.config().cancel_settle_secs
            );
        };
        self.discard(&entry);
        Ok(())
    }

    /// Starts a named service and returns its entry. The name is the entry's id, so `proc://<name>`
    /// and the `bash` call agree on it. A name already in the registry is refused; the caller stops
    /// it first when a start replaces a service.
    pub async fn start_service(
        &self,
        name: &str,
        request: JobRequest,
        mode: ServiceMode,
    ) -> Result<JobSummary> {
        self.start_service_cancellable(name, request, mode, &CancellationToken::new())
            .await
    }

    /// `start_service` for a call that can be aborted. A service has no deadline of its own, so
    /// the wait for a `lanes.maxToolTrees` slot is bounded by the default timeout.
    pub(crate) async fn start_service_cancellable(
        &self,
        name: &str,
        request: JobRequest,
        mode: ServiceMode,
        cancel: &CancellationToken,
    ) -> Result<JobSummary> {
        let default = self.config().default_timeout_secs;
        let bound = (default > 0.0).then(|| Duration::from_secs_f64(default));
        let (permit, _) = crate::tool_trees::acquire(bound, cancel).await?;
        let mut reservation = {
            let mut state = self.lock();
            if state.holds(name) {
                bail!("service {name} is already in the registry; stop it before starting it again");
            }
            self.reserve(&mut state, name.to_owned(), request.uncounted)?
        };
        let file = reservation.create_file().await?;
        self.launch(reservation, file, request, Some(mode), permit)
            .await?;
        let state = self.lock();
        let entry = state.entry(name)?;
        Ok(summary_of(name, entry))
    }

    /// Takes `id` for one start, and a job slot unless it is uncounted. The caller holds the lock, so a
    /// start's capacity check and its reservation cannot be interleaved with another's.
    fn reserve<'a>(
        &'a self,
        state: &mut State,
        id: String,
        uncounted: bool,
    ) -> Result<Reservation<'a>> {
        state.prune();
        if !uncounted && state.full() {
            bail!(
                "too many background jobs (bash.maxJobs {}); wait for or cancel one",
                state.config.max_jobs
            );
        }
        state.reserved.insert(id.clone(), uncounted);
        Ok(Reservation {
            jobs: self,
            id,
            output_path: PathBuf::new(),
            held: true,
            _in_flight: InFlight::new(),
        })
    }

    /// Waits, up to `SETTLE_STARTS_MAX`, for every start in this process to journal its entry, then
    /// flushes the journals, so a handover that follows leaves no started job unrecorded.
    pub async fn settle_starts() {
        let began = Instant::now();
        while STARTS_IN_FLIGHT.load(Ordering::SeqCst) > 0 {
            if began.elapsed() >= SETTLE_STARTS_MAX {
                eprintln!("frank-coding: a job start is still in flight; the handover goes on without it");
                break;
            }
            sleep(Duration::from_millis(SETTLE_STARTS_POLL_MS)).await;
        }
        super::flush_journals();
    }

    /// `settle_starts` for a process about to exec, which closes every pseudo-terminal it holds. Each
    /// running `pty: true` command is ended first and journaled as cut, so no shell is left without
    /// its terminal and the next image answers the call. The caller must exec with no await in
    /// between: a command started later is not ended.
    pub async fn settle_for_exec() {
        loop {
            Self::settle_starts().await;
            let registries: Vec<Arc<Jobs>> =
                pty_registries().iter().filter_map(Weak::upgrade).collect();
            let cut: Vec<_> = registries
                .iter()
                .map(|jobs| (jobs, jobs.cut_ptys()))
                .filter(|(_, ids)| !ids.is_empty())
                .collect();
            if cut.is_empty() {
                return;
            }
            let settles = cut.into_iter().map(|(jobs, ids)| {
                settle_ids(jobs, ids, jobs.config().kill_grace_ms as f64 / 1000.0)
            });
            for settled in futures_util::future::join_all(settles).await {
                if let Err(error) = settled {
                    eprintln!("frank-coding: a pty command did not end before the exec: {error:#}");
                }
            }
        }
    }

    /// Marks every running `pty: true` command cut, sends its group SIGTERM and returns the ids. A
    /// command already marked is left out, and so is one that has ended and whose capture is still being
    /// read: its exit file gives the next image its own end.
    fn cut_ptys(&self) -> Vec<String> {
        let mut state = self.lock();
        let mut ids = Vec::new();
        for (id, entry) in &mut state.entries {
            if entry.pty && !entry.cut && !entry.exited && entry.settled().is_none() {
                entry.cut = true;
                if let Some(group) = Pgid::new(entry.pid) {
                    term_group(group);
                }
                ids.push(id.clone());
            }
        }
        ids
    }

    /// Starts one process and records it under the reserved id. The process is spawned off the lock.
    async fn launch(
        &self,
        mut reservation: Reservation<'_>,
        file: File,
        request: JobRequest,
        mode: Option<ServiceMode>,
        permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<()> {
        // The group comes back tracked, so a failure's drop of the run below kills it.
        let (mut leader, group) = match request.pty {
            Some(config) => {
                let (child, group) = crate::bash::pty::spawn(&request, config, &file).await?;
                (Leader::Pty(child), group)
            }
            None => {
                let (child, group) =
                    spawn_shell(&request, &reservation.output_path, &file).await?;
                (Leader::Shell(child), group)
            }
        };
        let pid = leader.id().context("shell has no process id")?;
        let pgid = Pgid::new(pid).context("shell has no process id")?;
        let service = mode.map(|mode| {
            let release = group.release_handle();
            if mode == ServiceMode::Persist {
                release.release();
            }
            Service {
                mode,
                stdin: leader
                    .take_stdin()
                    .map(|stdin| Arc::new(tokio::sync::Mutex::new(stdin))),
                release: Some(release),
            }
        });
        // The job's own token: a turn that ends, a steer or an interrupt cancels neither. Its
        // lifetime is the registry's, which kills what is still running when it drops.
        let cancel = CancellationToken::new();
        let waiter = request
            .settle
            .as_ref()
            .map(|settle| Arc::clone(&settle.waiter));
        // The entry replaces the reservation under one hold of the lock.
        let mut state = self.lock();
        state.reserved.remove(&reservation.id);
        reservation.held = false;
        let id = reservation.id.clone();
        let output_path = reservation.output_path.clone();
        let run = Run {
            leader,
            pgid,
            group,
            permit,
            output: output_path.clone(),
            cancel: cancel.clone(),
            timeout: request.timeout,
            handover_deadline: if request.handover_on_timeout { request.timeout } else { None },
            kill_grace: Duration::from_millis(state.config.kill_grace_ms),
            read_chunk_bytes: request.read_chunk_bytes,
            settling: request.settle.map(Settling::new),
        };
        let session = state.session.clone();
        state.entries.insert(
            id.clone(),
            Entry {
                command: request.command,
                raw_command: request.raw_command,
                output_path,
                task: false,
                pid,
                leader_start: start_time(pid as i32),
                started_unix_ms: unix_ms_now(),
                timeout_ms: request.timeout.map(|limit| {
                    let limit = if request.handover_on_timeout { limit * 2 } else { limit };
                    limit.as_millis() as u64
                }),
                started: Instant::now(),
                cancel,
                phase: Phase::Running,
                unclaimed: false,
                exited: false,
                service,
                session,
                uncounted: request.uncounted,
                pty: request.pty.is_some(),
                cut: false,
                suppress: request.suppress,
            },
        );
        state.write_journal(&[]);
        if request.pty.is_some() {
            let mut registries = pty_registries();
            registries.retain(|held| held.strong_count() > 0 && !held.ptr_eq(&self.this));
            registries.push(self.this.clone());
        }
        let jobs = self.this.clone();
        let capture = run.output.clone();
        let (max_lines, max_bytes) = (state.config.max_lines, state.config.output_max_bytes);
        let bound = state.config.wait_max_secs;
        tokio::spawn(async move {
            let (end, output) = run.supervise().await;
            if let Some(jobs) = jobs.upgrade() {
                jobs.mark_exited(&id);
            }
            let tail =
                Tail::read_off_loop(move || File::open(capture), max_lines, max_bytes, bound).await;
            if let Some(jobs) = jobs.upgrade() {
                jobs.settle(&id, end, output, waiter.as_deref(), tail);
            }
        });
        Ok(())
    }

    /// Writes to a running service's stdin, with a newline added when the content does not end
    /// with one. Answers the bytes written, the added newline included.
    pub async fn send_stdin(&self, id: &str, content: &str) -> Result<usize> {
        let stdin = {
            let state = self.lock();
            let entry = state.entry(id)?;
            let Some(service) = &entry.service else {
                bail!("{id} is a background job; only a named service takes stdin");
            };
            if entry.settled().is_some() {
                bail!("service {id} is not running");
            }
            service
                .stdin
                .as_ref()
                .map(Arc::clone)
                .ok_or_else(|| anyhow!("service {id} has no stdin"))?
        };
        let mut line = content.to_owned();
        if !line.ends_with('\n') {
            line.push('\n');
        }
        let mut stdin = stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .with_context(|| format!("writing stdin of service {id}"))?;
        stdin
            .flush()
            .await
            .with_context(|| format!("flushing stdin of service {id}"))?;
        Ok(line.len())
    }

    /// Sets a service's lifecycle and returns its entry.
    pub fn set_mode(&self, id: &str, mode: ServiceMode) -> Result<JobSummary> {
        let mut state = self.lock();
        if !state.entries.contains_key(id) {
            let known: Vec<&str> = state
                .ordered()
                .into_iter()
                .map(|(id, _)| id.as_str())
                .collect();
            return Err(unknown_job(id, &known));
        }
        let entry = state
            .entries
            .get_mut(id)
            .expect("the entry was just checked");
        // A settled entry has no group to own (its pgid may be reused), so it is neither released nor re-tracked.
        let live = entry.settled().is_none()
            && process_alive(entry.pid as i32)
            && entry.leader_start.is_none_or(|s| start_time(entry.pid as i32) == Some(s));
        let Some(service) = &mut entry.service else {
            bail!("{id} is a background job; only a named service has a lifecycle to set");
        };
        service.mode = mode;
        if live && let Some(release) = &service.release {
            match mode {
                ServiceMode::Persist => release.release(),
                ServiceMode::Session => release.retrack(),
            }
        }
        // Both modes journal, so a Session service does not reload as Persist.
        state.write_journal(&[]);
        let entry = state.entries.get(id).expect("the entry was just updated");
        Ok(summary_of(id, entry))
    }

    /// Whether a start would refuse because `max_jobs` jobs are running. It prunes as `start` does.
    pub fn at_capacity(&self) -> bool {
        let mut state = self.lock();
        // The answer counts running entries only, so pruning settled entries cannot change it.
        state.prune();
        state.full()
    }

    /// Whether the job holds no `bash.maxJobs` slot, as its start decided. See `JobRequest::uncounted`.
    pub(crate) fn is_uncounted(&self, id: &str) -> Result<bool> {
        Ok(self.lock().entry(id)?.uncounted)
    }

    /// Whether the job was a `pty: true` command that lost its terminal with the process that held it.
    pub fn was_cut(&self, id: &str) -> Result<bool> {
        let state = self.lock();
        Ok(matches!(
            state.entry(id)?.settled(),
            Some(Settled { end: End::Cut(_), .. })
        ))
    }

    /// Whether the call that started the job asked for a quiet reply. See `JobRequest::suppress`.
    pub(crate) fn is_suppressed(&self, id: &str) -> Result<bool> {
        Ok(self.lock().entry(id)?.suppress)
    }

    /// Whether the job has ended and its capture's tail is read.
    fn is_settled(&self, id: &str) -> Result<bool> {
        Ok(matches!(
            self.lock().entry(id)?.settled(),
            Some(Settled { tail: Some(_), .. })
        ))
    }

    /// Waits until the job settles or `max_secs` runs out. A fired `cancel` aborts the wait only.
    pub async fn settle_within(
        &self,
        id: &str,
        max_secs: f64,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.poll_within(max_secs, cancel, || self.is_settled(id))
            .await
    }

    /// Waits until the job settles, with no budget. A fired `cancel` aborts the wait with `Command aborted`.
    pub async fn settle_until(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
        // Subscribed before the first check, so a settle between a check and the wait still wakes it.
        let mut settles = self.settled_watch();
        while !self.is_settled(id)? {
            tokio::select! {
                biased;
                _ = settles.changed() => {}
                () = cancel.cancelled() => {
                    // The run loop (frank-agent agent_loop.rs) selects on the same token; yielding
                    // lets its own abort reply win, as it did when a wait saw the cancel only on
                    // its next poll.
                    tokio::task::yield_now().await;
                    bail!("Command aborted")
                }
            }
        }
        Ok(())
    }

    /// Blocks for `max_secs` or until `cancel` fires, with no job to watch. A fired `cancel` aborts the wait only.
    pub async fn pause(&self, max_secs: f64, cancel: &CancellationToken) -> Result<()> {
        self.poll_within(max_secs, cancel, || Ok(false)).await
    }

    /// Checks `done` now and after each settle until it reports true or `max_secs` runs out. A fired
    /// `cancel` aborts the wait with `Command aborted`.
    async fn poll_within(
        &self,
        max_secs: f64,
        cancel: &CancellationToken,
        done: impl Fn() -> Result<bool>,
    ) -> Result<()> {
        let budget = Duration::try_from_secs_f64(max_secs)
            .map_err(|_| anyhow!("Invalid wait budget: must be a finite number of seconds"))?;
        let began = Instant::now();
        let mut settles = self.settled_watch();
        while !done()? {
            tokio::select! {
                biased;
                _ = settles.changed() => {}
                () = cancel.cancelled() => {
                    tokio::task::yield_now().await;
                    bail!("Command aborted")
                }
                () = sleep(budget.saturating_sub(began.elapsed())) => break,
            }
        }
        Ok(())
    }

    /// Waits up to `max_secs` for the job to settle and returns its outcome, running or not. A
    /// fired `cancel` token aborts the wait only; the job keeps running.
    pub async fn wait(
        &self,
        id: &str,
        max_secs: f64,
        cancel: &CancellationToken,
    ) -> Result<JobOutcome> {
        self.settle_within(id, max_secs, cancel).await?;
        self.outcome_marking_reported(id).await
    }

    /// The job's outcome as it stands. A settled job's output is the tail read when it settled; a
    /// running one's is what the capture holds now, read on the blocking pool.
    pub async fn outcome(&self, id: &str) -> Result<JobOutcome> {
        let report = {
            let state = self.lock();
            outcome_of(state.entry(id)?, &state.config)
        };
        Ok(report.read().await)
    }

    /// The exit code if the job has settled. The lock covers only the registry row, not the
    /// capture file, so a readiness poll can ask without reading the log.
    pub fn settled_code(&self, id: &str) -> Result<Option<i32>> {
        let state = self.lock();
        Ok(state.entry(id)?.settled().map(|settled| settled.end.code()))
    }

    /// The whole capture file, lossily decoded. Unlike `body`, it is not cut to any line or byte
    /// limit.
    pub fn capture(&self, id: &str) -> Result<String> {
        let path = self.lock().entry(id)?.output_path.clone();
        let bytes = std::fs::read(&path)
            .with_context(|| format!("reading capture file {}", capture_name(&path)))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Opens a job's capture once, so a live tail reads it through one handle. The registry lock
    /// is held only to copy the path.
    pub(crate) fn open_capture(&self, id: &str) -> Result<File> {
        let path = self.lock().entry(id)?.output_path.clone();
        let name = capture_name(&path);
        std::fs::File::open(&path).with_context(|| format!("reading capture file {name}"))
    }

    /// The registry lock is held only to copy the path; the read, on the blocking pool, is the bytes
    /// written since `offset`, at most `max_bytes`.
    pub(crate) async fn capture_since(
        &self,
        id: &str,
        offset: u64,
        max_bytes: usize,
    ) -> Result<(u64, Vec<u8>)> {
        let path = self.lock().entry(id)?.output_path.clone();
        let name = capture_name(&path);
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = std::fs::File::open(&path)?;
            let len = file.metadata()?.len();
            if offset >= len || max_bytes == 0 {
                return Ok((len, Vec::new()));
            }
            file.seek(SeekFrom::Start(offset))?;
            let mut bytes = Vec::new();
            file.take(max_bytes as u64).read_to_end(&mut bytes)?;
            Ok::<_, std::io::Error>((len, bytes))
        })
        .await
        .map_err(std::io::Error::other)
        .and_then(|read| read)
        .with_context(|| format!("reading capture file {name}"))
    }

    /// The outcome of a job whose caller hands it to the model. A settled job is marked reported
    /// under the same lock that reads it, so `drain_completions` never delivers it again.
    pub async fn outcome_marking_reported(&self, id: &str) -> Result<JobOutcome> {
        Ok(self.completion(id, true).await?.1)
    }

    /// The summary and outcome of a job; with `mark`, a settled job is marked reported under the
    /// same lock. A capture still to be read (a running job's) is read after the lock is released.
    /// With `mark`, a job adopted already ended is first waited for until its tail is read, so no
    /// await follows the mark: a call dropped here has not lost the completion.
    pub async fn completion(&self, id: &str, mark: bool) -> Result<(JobSummary, JobOutcome)> {
        if mark {
            let mut settles = self.settled_watch();
            while matches!(
                self.lock().entry(id)?.settled(),
                Some(Settled { tail: None, .. })
            ) {
                // The sender is `self`'s, so the channel stays open while this borrows it.
                let _ = settles.changed().await;
            }
        }
        let (summary, report) = {
            let mut state = self.lock();
            let summary = summary_of(id, state.entry(id)?);
            let report = outcome_of(state.entry(id)?, &state.config);
            if mark {
                mark_settled_reported(&mut state, id);
            }
            (summary, report)
        };
        Ok((summary, report.read().await))
    }

    /// Marks a settled job reported without reading its output; a running one stays as it is.
    pub fn mark_reported(&self, id: &str) -> Result<()> {
        let mut state = self.lock();
        state.entry(id)?;
        mark_settled_reported(&mut state, id);
        Ok(())
    }

    /// The oldest job started with `command` that no reply has reported yet, running or settled, and
    /// that is not in `taken`. A handover's cut calls are answered in the order they were made, so each
    /// takes the oldest job the calls before it did not take. A named service is never a match: it
    /// does not settle, so a resume wait would only burn its cap on it.
    pub fn unreported_by_command(&self, command: &str, taken: &[String]) -> Option<String> {
        let state = self.lock();
        state
            .ordered()
            .into_iter()
            .find(|(id, entry)| {
                !entry.task
                    && entry.service.is_none()
                    && entry.raw_command == command
                    && !taken.contains(id)
                    && entry.settled().is_none_or(|settled| !settled.reported)
            })
            .map(|(id, _)| id.clone())
    }

    /// Removes a settled job and queues the removal of its capture and exit file. A running job stays and yields `None`.
    /// The capture is read with the registry lock released, so a slow disk holds only this caller.
    /// It can read a file, so it runs on the blocking pool.
    pub fn take(&self, id: &str) -> Result<Option<JobOutcome>> {
        let config = self.config();
        let Some(entry) = self.claim(id)? else {
            return Ok(None);
        };
        let outcome = outcome_of(&entry, &config).read_blocking();
        self.discard(&entry);
        Ok(Some(outcome))
    }

    /// Moves a settled entry out of the registry; a running one stays. The caller then owns it: no
    /// other method finds it, so none reads it a second time, prunes it or removes its files.
    fn claim(&self, id: &str) -> Result<Option<Entry>> {
        let mut state = self.lock();
        if state.entry(id)?.settled().is_none() {
            return Ok(None);
        }
        Ok(state.entries.remove(id))
    }

    /// Queues the removal of a claimed entry's files, then journals it out.
    fn discard(&self, entry: &Entry) {
        remove_run_files(entry);
        discard_untaken(entry);
        self.lock().write_journal(&[]);
    }

    /// The output a bash call that waited on the job was replied with, built by the job's supervisor
    /// from the whole run. Taken once: later calls get `None`.
    pub(crate) fn take_settled_output(
        &self,
        id: &str,
    ) -> Result<Option<Result<Output, anyhow::Error>>> {
        let mut state = self.lock();
        state.entry(id)?;
        let Some(Entry {
            phase: Phase::Settled(settled),
            ..
        }) = state.entries.get_mut(id)
        else {
            return Ok(None);
        };
        Ok(settled.output.take())
    }

    /// Kills the job and waits up to `cancel_settle_secs` for it to settle. It does not mark the
    /// job reported, so the caller can still read its capture before the registry may prune it.
    pub async fn kill_and_settle(&self, id: &str) -> Result<()> {
        self.kill(id)?;
        let budget = self.config().cancel_settle_secs;
        self.settle_within(id, budget, &CancellationToken::new())
            .await
    }

    /// Kills the job, waits up to `cancel_settle_secs` for it to settle, and returns its outcome.
    /// A settled job is marked reported; one still running after the budget reads as running.
    pub async fn cancel_and_settle(&self, id: &str) -> Result<JobOutcome> {
        self.kill_and_settle(id).await?;
        self.outcome_marking_reported(id).await
    }

    /// Stops every job and session service still running, and waits for each to settle. Each group
    /// gets SIGTERM first, so each member can run its own exit handling.
    /// A job still running after `[bash] killGraceMs` is cancelled, which SIGKILLs its group. A
    /// settled job is untouched, and a `persist` service is skipped, as the registry's Drop skips it.
    /// It returns the jobs it stopped, as they were when it stopped them.
    pub async fn stop_running(&self) -> Result<Vec<JobSummary>> {
        let grace = self.config().kill_grace_ms as f64 / 1000.0;
        let (ids, stopped) = {
            let state = self.lock();
            let mut ids = Vec::new();
            let mut stopped = Vec::new();
            for (id, entry) in &state.entries {
                if entry.settled().is_none() && !keeps_running(entry) {
                    if let Some(group) = Pgid::new(entry.pid) {
                        term_group(group);
                    }
                    ids.push(id.clone());
                    stopped.push(summary_of(id, entry));
                }
            }
            (ids, stopped)
        };
        settle_ids(self, ids, grace).await?;
        Ok(stopped)
    }

    /// Stops every plain job (no service) that has run `secs` seconds or more, the way `stop_running`
    /// stops each one: SIGTERM to its group, then the kill after `[bash] killGraceMs`. Each stopped job
    /// settles unreported, so the next wake turn delivers its capture (`drain_completions`). A yield
    /// seat's job wait calls this when a job passes `lanes.yieldJobWaitSecs`.
    pub async fn stop_older_than(&self, secs: u64) -> Result<()> {
        let grace = self.config().kill_grace_ms as f64 / 1000.0;
        let ids = {
            let state = self.lock();
            let mut ids = Vec::new();
            for (id, entry) in &state.entries {
                if entry.settled().is_none()
                    && entry.service.is_none()
                    && entry.started.elapsed().as_secs() >= secs
                {
                    if let Some(group) = Pgid::new(entry.pid) {
                        term_group(group);
                    }
                    ids.push(id.clone());
                }
            }
            ids
        };
        settle_ids(self, ids, grace).await
    }

    /// Ends every named service whose mode is `session`: the service dies with the session that
    /// started it, and a session swap or delete ends that session. Jobs and `persist` services
    /// are untouched, so they can carry across the swap.
    pub async fn end_session_services(&self) -> Result<()> {
        let grace = self.config().kill_grace_ms as f64 / 1000.0;
        let ids = {
            let state = self.lock();
            let mut ids = Vec::new();
            for (id, entry) in &state.entries {
                let session_service = entry
                    .service
                    .as_ref()
                    .is_some_and(|service| service.mode == ServiceMode::Session);
                if entry.settled().is_none() && session_service {
                    if let Some(group) = Pgid::new(entry.pid) {
                        term_group(group);
                    }
                    ids.push(id.clone());
                }
            }
            ids
        };
        settle_ids(self, ids, grace).await
    }

    pub fn kill(&self, id: &str) -> Result<()> {
        let state = self.lock();
        let entry = state.entry(id)?;
        entry.cancel.cancel();
        // Signalled under the lock while the leader is still the same live process: settle takes this
        // lock, so the group cannot end between the check and the kill. A persist or adopted
        // supervisor may never see the token, so the group is signalled here too.
        if entry.settled().is_none()
            && process_alive(entry.pid as i32)
            && entry
                .leader_start
                .is_none_or(|start| start_time(entry.pid as i32) == Some(start))
            && let Some(group) = Pgid::new(entry.pid)
        {
            kill_group(group);
        }
        Ok(())
    }

    /// Marks a job whose completion no one is owed, running or settled, so `drain_completions`
    /// delivers nothing for it, also after a restart.
    pub fn disown(&self, id: &str) -> Result<()> {
        let mut state = self.lock();
        state.entry(id)?;
        if let Some(entry) = state.entries.get_mut(id) {
            entry.unclaimed = true;
            if let Phase::Settled(settled) = &mut entry.phase {
                settled.reported = true;
            }
        }
        state.write_journal(&[]);
        Ok(())
    }

    /// Kills a job whose id the model was never given, because its call was cancelled or dropped,
    /// and disowns it. A job already handed over must not come here.
    pub(crate) fn kill_unclaimed(&self, id: &str) -> Result<()> {
        self.disown(id)?;
        self.kill(id)
    }

    pub fn summaries(&self) -> Vec<JobSummary> {
        let state = self.lock();
        state
            .ordered()
            .into_iter()
            .map(|(id, entry)| summary_of(id, entry))
            .collect()
    }

    /// The running and undelivered plain background jobs (no service), as `(running, undelivered)`,
    /// and the age in whole seconds of the oldest running one.
    pub fn plain_work(&self) -> (usize, usize, u64) {
        let state = self.lock();
        state
            .entries
            .values()
            .filter(|entry| entry.service.is_none() && belongs_here(state.session.as_deref(), entry))
            .fold(
                (0, 0, 0),
                |(running, undelivered, oldest), entry| match &entry.phase {
                    Phase::Running => (
                        running + 1,
                        undelivered,
                        oldest.max(entry.started.elapsed().as_secs()),
                    ),
                    // Not deliverable until its tail is read, so it still counts as running.
                    Phase::Settled(settled) if !settled.reported && settled.tail.is_none() => {
                        (running + 1, undelivered, oldest)
                    }
                    Phase::Settled(settled) if !settled.reported => {
                        (running, undelivered + 1, oldest)
                    }
                    Phase::Settled(_) => (running, undelivered, oldest),
                },
            )
    }

    fn mark_exited(&self, id: &str) {
        if let Some(entry) = self.lock().entries.get_mut(id) {
            entry.exited = true;
        }
    }

    /// Waits until no ended job is still having its capture read, so the drain that follows carries
    /// its completion. A running job is not waited for. Each read ends by
    /// `bash.jobWaitMaxSecs` (`Tail::read_off_loop`), so this returns.
    pub async fn reads_landed(&self) {
        let mut settles = self.settled_watch();
        while {
            let state = self.lock();
            state.entries.values().any(|entry| {
                !entry.unclaimed
                    && belongs_here(state.session.as_deref(), entry)
                    && match &entry.phase {
                        Phase::Running => entry.exited,
                        Phase::Settled(settled) => !settled.reported && settled.tail.is_none(),
                    }
            })
        } {
            // The sender is `self`'s, so the channel stays open while this borrows it.
            let _ = settles.changed().await;
        }
    }

    /// Every settled entry not yet reported, each once, in start order, as its summary and when it
    /// ended. Marks them reported.
    pub fn drain_completions(&self) -> Vec<(JobSummary, JobOutcome)> {
        self.drain(false)
    }

    /// `drain_completions` for a notice message. The journal keeps each job unreported until
    /// `notice_saved` names it, once the transcript holds the notice.
    pub fn drain_for_notice(&self) -> Vec<(JobSummary, JobOutcome)> {
        self.drain(true)
    }

    /// Journals as reported the jobs whose notice the transcript now holds.
    pub fn notice_saved(&self, ids: &[String]) {
        let mut state = self.lock();
        for id in ids {
            if let Some(Phase::Settled(settled)) = state.entries.get_mut(id).map(|entry| &mut entry.phase) {
                settled.unsaved = false;
            }
        }
        state.write_journal(&[]);
    }

    fn drain(&self, unsaved: bool) -> Vec<(JobSummary, JobOutcome)> {
        let mut state = self.lock();
        let config = state.config.clone();
        let current = state.session.clone();
        let ids: Vec<String> = state
            .ordered()
            .into_iter()
            .map(|(id, _)| id.clone())
            .collect();
        let mut completions = Vec::new();
        for id in ids {
            let Some(entry) = state.entries.get_mut(&id) else {
                continue;
            };
            if !belongs_here(current.as_deref(), entry) {
                continue;
            }
            if let Phase::Settled(settled) = &mut entry.phase
                && !settled.reported
            {
                // An adopted job whose tail is still being read holds back the later ones, so
                // they arrive in start order. Its read counts as a settle, which drains again.
                if settled.tail.is_none() {
                    break;
                }
                settled.reported = true;
                settled.unsaved = unsaved;
                completions.push((
                    summary_of(&id, entry),
                    outcome_of(entry, &config),
                    entry.suppress,
                ));
            }
        }
        if !completions.is_empty() {
            state.write_journal(&[]);
        }
        drop(state);
        completions
            .into_iter()
            // Every one is settled with its tail read, so no file is read here.
            .map(|(summary, report, suppress)| {
                let mut outcome = report.read_blocking();
                if suppress {
                    outcome.suppress_output();
                }
                (summary, outcome)
            })
            .collect()
    }

    pub fn journal_answer(&self, ask: &str, body: &str) {
        let mut state = self.lock();
        state.answers.push(journal::AnswerRecord {
            ask: ask.to_owned(),
            body: body.to_owned(),
        });
        state.write_journal(&[]);
    }

    /// Removes the first journaled answer to `ask` with this body, once the transcript has it.
    pub fn take_answer(&self, ask: &str, body: &str) {
        let mut state = self.lock();
        let Some(index) = state
            .answers
            .iter()
            .position(|answer| answer.ask == ask && answer.body == body)
        else {
            return;
        };
        state.answers.remove(index);
        state.write_journal(&[]);
    }

    pub fn pending_answers(&self) -> Vec<(String, String)> {
        let state = self.lock();
        state
            .answers
            .iter()
            .map(|answer| (answer.ask.clone(), answer.body.clone()))
            .collect()
    }
}

/// Marks a settled entry reported, so `drain_completions` never delivers it again.
fn mark_settled_reported(state: &mut State, id: &str) {
    if let Some(Phase::Settled(settled)) = state.entries.get_mut(id).map(|entry| &mut entry.phase)
        && !settled.reported
    {
        settled.reported = true;
        state.write_journal(&[]);
    }
}

/// Kills the group of every job still running, so a job never outlives the registry that started
/// it, and removes every capture, exit file and untaken output spill the registry holds. A settled
/// entry is skipped for the kill: its supervisor already ended the group, so its id may be reused. A
/// service whose mode is `persist` is skipped for both, so it keeps running and keeps its capture. A
/// journaled job of another session is skipped for both too: its owner's journal holds it.
impl Drop for Jobs {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let leaving: Vec<String> = state
            .entries
            .iter()
            .filter(|(_, entry)| !keeps_running(entry))
            .map(|(id, _)| id.clone())
            .collect();
        // Drop cannot report an error. A journal left stale names jobs or answers this drop has
        // ended.
        let keeps = state.entries.values().any(keeps_running) || !state.answers.is_empty();
        if !state.released_unowed {
            match state.journal.as_mut() {
                // With no persistent entry, this drop queues every capture for removal, so the journal
                // names nothing and is removed with them. The writer finishes first: a snapshot
                // still queued would be written after the removal and recreate the file.
                Some(writer) if !keeps => {
                    writer.finish();
                    let _ = std::fs::remove_file(writer.path());
                }
                _ => state.write_journal(&leaving),
            }
        }
        for entry in state.entries.values() {
            if keeps_running(entry) || (state.released_unowed && !session_service(entry)) {
                continue;
            }
            // A journaled job of another session is also held by its owner's journal, which keeps its
            // process and capture. This registry's copy drops only its own spill.
            let owned_elsewhere = state.journal.is_some()
                && !entry.task
                && !belongs_here(state.session.as_deref(), entry);
            if owned_elsewhere {
                discard_untaken(entry);
                continue;
            }
            if entry.settled().is_none() {
                if entry.task {
                    // A task lives in this process, so ending its token ends its work and the
                    // blocking thread that watches the token. Without it the work would run on
                    // with no registry left to settle into, and write a capture this drop removed.
                    entry.cancel.cancel();
                } else if let Some(group) = Pgid::new(entry.pid) {
                    kill_group(group);
                }
            }
            remove_run_files(entry);
            discard_untaken(entry);
        }
    }
}

fn session_service(entry: &Entry) -> bool {
    entry
        .service
        .as_ref()
        .is_some_and(|service| service.mode == ServiceMode::Session)
}

/// Whether an entry outlives the registry: a persistent service does, a job and a session service
/// do not.
fn keeps_running(entry: &Entry) -> bool {
    entry
        .service
        .as_ref()
        .is_some_and(|service| service.mode == ServiceMode::Persist)
}

/// Waits for the named ids through their grace, then kills and settles any that are still
/// running. The tail `stop_running` and `end_session_services` share.
async fn settle_ids(jobs: &Jobs, ids: Vec<String>, grace: f64) -> Result<()> {
    let never = CancellationToken::new();
    let waits = ids.iter().map(|id| jobs.settle_within(id, grace, &never));
    for settled in futures_util::future::join_all(waits).await {
        settled?;
    }
    for id in &ids {
        if jobs.summaries().iter().any(|s| s.running && s.id == *id) {
            jobs.kill_and_settle(id).await?;
        }
    }
    Ok(())
}

/// The entry as the tools and `proc://` read it.
fn summary_of(id: &str, entry: &Entry) -> JobSummary {
    let end = entry.settled().map(|settled| settled.end);
    JobSummary {
        id: id.to_owned(),
        command: entry.command.clone(),
        kind: match &entry.service {
            Some(_) => Kind::Service,
            None => Kind::Job,
        },
        mode: entry.service.as_ref().map(|service| service.mode),
        running: end.is_none(),
        exit_code: end.map(End::code),
        timed_out: matches!(end, Some(End::TimedOut(_))),
        cancelled: end.is_some_and(End::cancelled),
        signalled: end.is_some_and(End::signalled),
        output_path: entry.output_path.clone(),
        wall_secs: entry.wall_secs(),
        started: Some(entry.started),
    }
}

/// The next job id that no entry holds. A service may be named `job-<n>`, so the counter skips it.
fn next_job_id(state: &mut State) -> String {
    loop {
        state.next_id += 1;
        let id = format!("job-{}", state.next_id);
        if !state.holds(&id) {
            return id;
        }
    }
}

/// An entry's outcome as taken under the registry lock. A tail not read yet is read by `read`,
/// through a handle opened under the lock, so a prune or a `take` that removes the file cannot
/// lose its content.
struct Report {
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    signalled: bool,
    wall_secs: f64,
    capture: Result<Tail, std::io::Result<File>>,
    max_lines: usize,
    max_bytes: usize,
    bound_secs: f64,
}

impl Report {
    /// Called with the registry lock released. A capture still to be read is read on the blocking
    /// pool.
    async fn read(mut self) -> JobOutcome {
        if let Err(file) = self.capture {
            let (max_lines, max_bytes) = (self.max_lines, self.max_bytes);
            self.capture =
                Ok(Tail::read_off_loop(move || file, max_lines, max_bytes, self.bound_secs).await);
        }
        self.read_blocking()
    }

    /// `read` for a thread that may block: it reads a capture not read yet where it stands.
    fn read_blocking(self) -> JobOutcome {
        let tail = self
            .capture
            .unwrap_or_else(|file| Tail::read(file, self.max_lines, self.max_bytes));
        JobOutcome {
            exit_code: self.exit_code,
            timed_out: self.timed_out,
            cancelled: self.cancelled,
            signalled: self.signalled,
            wall_secs: self.wall_secs,
            output: tail.output,
            truncated: tail.truncated,
        }
    }
}

fn outcome_of(entry: &Entry, config: &JobsConfig) -> Report {
    let end = entry.settled().map(|settled| settled.end);
    let exit_code = end.map(End::code);
    let timed_out = matches!(end, Some(End::TimedOut(_)));
    let cancelled = end.is_some_and(End::cancelled);
    let signalled = end.is_some_and(End::signalled);
    let capture = entry
        .settled()
        .and_then(|settled| settled.tail.clone())
        .ok_or_else(|| File::open(&entry.output_path));
    Report {
        exit_code,
        timed_out,
        cancelled,
        signalled,
        wall_secs: entry.wall_secs(),
        capture,
        max_lines: config.max_lines,
        max_bytes: config.output_max_bytes,
        bound_secs: config.wait_max_secs,
    }
}

/// The capture's length in bytes and its last `max_bytes` bytes, read through an open handle. The
/// length is the watermark a live tail compares against, so no cursor is kept.
pub(crate) fn capture_tail_of(file: &mut File, max_bytes: usize) -> Result<(u64, Vec<u8>)> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata().context("reading capture file")?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(max_bytes as u64)))
        .context("reading capture file")?;
    let mut bytes = Vec::with_capacity(max_bytes.min(len as usize));
    file.take(max_bytes as u64)
        .read_to_end(&mut bytes)
        .context("reading capture file")?;
    Ok((len, bytes))
}

/// Queues the removal of an entry's capture and its exit file. A journal that still named the entry would
/// re-adopt a job whose files are gone, so both go with it.
fn remove_run_files(entry: &Entry) {
    queue_unlink(entry.output_path.clone());
    queue_unlink(exit_path(&entry.output_path));
}

/// Removes the spill file of a settled output that no reply took. Dropping the entry alone would
/// leave the file behind.
fn discard_untaken(entry: &Entry) {
    if let Phase::Settled(Settled {
        output: Some(Ok(output)),
        ..
    }) = &entry.phase
    {
        output.remove_spill();
    }
}
