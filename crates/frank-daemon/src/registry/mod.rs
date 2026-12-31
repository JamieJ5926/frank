//! Every session the daemon holds: where each one is looked up, what it reports, and how a turn is
//! admitted.
//!
//! A session outlives the connection that opened it, the turn that runs on it and, through its
//! descriptor, the daemon process. The registry is the one place that decides which session a
//! name addresses, so `Prompt`, `Steer`, `Cancel`, `Attach`, `SwitchSession` and `frank daemon ps`
//! all resolve against the same rule rather than each re-implementing a lookup.
//!
//! One thread owns the registry (`Chat` holds `Rc` and `RefCell` and cannot cross threads), so
//! every field is a `Cell`/`RefCell` and an entry is shared by `Rc`. Nothing here holds a borrow
//! across a turn: an entry is cloned out of the table first.
//!
//! Source: old Frank `crates/frank_daemon/src/registry.rs` at b134a9536, the lookup, admission and
//! report shapes only. The run engines, hub lanes, roster, landing actor, recovered transcripts,
//! listener websocket and rate gates are not DM2.

mod adopt;
mod asks;
mod carry;
mod close;
mod entry;
mod handover;
mod held_files;
mod recovery;
mod restore;
mod run;
mod run_join;
mod save;
mod shutdown;
mod stop_observe;
mod wake;
mod print_profile;
pub use adopt::OpenFailed;
pub(crate) use entry::subscriber_channel;
pub use entry::{Role, SessionEntry};
pub(crate) use shutdown::{cut_foreground_jobs, exit_without_dropping_jobs};
pub use shutdown::{Handed, cut_mark_after_adopt};
pub use stop_observe::Settled;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Weak};
use std::time::Duration;

use anyhow::Context;
use frank_runtime::runtime::setup::names_session_file;
use frank_runtime::runtime::{Chat, SteerCaps};
use frank_rpc::daemon::{DaemonPaths, Limits};
use frank_types::now_ms;
use frank_panel_wire::SessionRowView;
use frank_types::{LaneState, Message, UserContent, UserMessageContent};
use tokio::sync::{Mutex, OwnedMutexGuard, watch};
use tokio::task::JoinHandle;

use crate::admission::Admission;
use crate::descriptor::{Descriptor, Descriptors};
use crate::lanes::LaneRuntime;
use crate::{idle_evict, ps, steer};
use frank_config::roots::{RootRegistry, RootSpec};
use held_files::{FileId, HeldFiles, spelled};

/// What a client's session name addresses.
#[derive(Clone)]
pub enum Resolved {
    /// A session the daemon holds, loaded or unloaded.
    Session(Rc<SessionEntry>),
    /// A configured root with no session yet: the project to open one in.
    Root(RootSpec),
    /// A title two or more held sessions share, which addresses none of them.
    SharedTitle(SharedTitle),
}

/// A title two or more held sessions share, with their ids in order.
#[derive(Clone, Debug)]
pub struct SharedTitle {
    pub title: String,
    pub ids: Vec<String>,
}

impl std::fmt::Display for SharedTitle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "more than one session titled {}: {}; name it by id", self.title, self.ids.join(", "))
    }
}

pub struct Registry {
    descriptors: Descriptors,
    roots: RefCell<RootRegistry>,
    roots_path: PathBuf,
    /// The daemon directory: its pause marker says whether the ask loop may start a round.
    daemon_dir: PathBuf,
    admission: Admission,
    sessions: RefCell<HashMap<String, Rc<SessionEntry>>>,
    /// Each parked session's file, to its id: a lookup by file is one map read.
    held_files: RefCell<HeldFiles>,
    /// Counts every park and unpark, so the panel follows the held set only when it changed.
    membership: Cell<u64>,
    /// True once the stored roots are open. Requests that build a session wait for it.
    roots_opened: tokio::sync::watch::Sender<bool>,
    run_joiner: run_join::RunJoiner,
    /// True once a drain began: from then on a new turn is refused.
    stopping: Cell<bool>,
    /// This drain released a plain job it did not owe. The stop then exits without dropping
    /// the runtime, so `Jobs::drop` does not kill that job.
    drain_released_jobs: Cell<bool>,
    /// True while a reload's drain holds each chat turn before its next model request. A watch, so
    /// a turn that reads it and then waits cannot miss the release.
    reload_drain: watch::Sender<bool>,
    idle_evict_secs: u64,
    session_retention_days: u64,
    /// Session ids whose chat an `adopt` is building, with how many builds are in flight. A prune skips
    /// them: removing one mid-load would orphan the chat the load installs.
    loading: RefCell<HashMap<String, usize>>,
    /// The session files an open holds or waits for. A lock lives only as long as a guard or a waiter does.
    opening: RefCell<Vec<(PathBuf, Weak<Mutex<()>>)>>,
    repo_dirs: RefCell<HashMap<PathBuf, String>>,
    lanes: Rc<LaneRuntime>,
}

impl Registry {
    /// Open the daemon directory's sessions: one unloaded entry per descriptor, plus the roots a
    /// client may name.
    pub fn open(paths: &DaemonPaths, limits: &Limits, lanes: Rc<LaneRuntime>) -> anyhow::Result<Self> {
        // The daemon starts without its roots rather than refusing to start on a bad row.
        let roots_path = paths.dir().join(&limits.roots_file);
        let roots = match RootRegistry::load(&roots_path) {
            Ok(roots) => roots,
            Err(error) => {
                eprintln!("frank-daemon: roots file not loaded, starting with no roots: {error:#}");
                RootRegistry::default()
            }
        };
        let registry = Self {
            descriptors: Descriptors::new(paths.dir()),
            roots: RefCell::new(roots),
            roots_path,
            daemon_dir: paths.dir().to_path_buf(),
            admission: Admission::new(limits.max_running_turns, limits.max_queued_turns),
            sessions: RefCell::new(HashMap::new()),
            held_files: RefCell::new(HeldFiles::default()),
            membership: Cell::new(0),
            roots_opened: tokio::sync::watch::channel(false).0,
            run_joiner: run_join::RunJoiner::new(),
            stopping: Cell::new(false),
            drain_released_jobs: Cell::new(false),
            reload_drain: watch::channel(false).0,
            idle_evict_secs: limits.session_idle_evict_secs,
            session_retention_days: limits.session_retention_days,
            loading: RefCell::new(HashMap::new()),
            opening: RefCell::default(),
            repo_dirs: RefCell::new(HashMap::new()),
            lanes,
        };
        registry.recover()?;
        Ok(registry)
    }

    pub fn admission(&self) -> &Admission {
        &self.admission
    }

    /// The main checkout for `cwd` ([`frank_rpc::project::project_root`]), computed on first sight
    /// and kept for the daemon's life: a session holds one cwd, and the project root of a cwd changes
    /// only when a `.git` is created or removed above it, which a held session does not do.
    pub fn repo_dir(&self, cwd: &Path) -> String {
        let mut repo_dirs = self.repo_dirs.borrow_mut();
        if let Some(dir) = repo_dirs.get(cwd) {
            return dir.clone();
        }
        let dir = frank_rpc::project::project_root(cwd).to_string_lossy().into_owned();
        repo_dirs.insert(cwd.to_path_buf(), dir.clone());
        dir
    }

    /// The session with exactly this id.
    pub fn session(&self, id: &str) -> Option<Rc<SessionEntry>> {
        self.sessions.borrow().get(id).cloned()
    }

    /// The session `name` addresses: an id, a unique id prefix, a descriptor title, or a
    /// configured root label. An ambiguous prefix or a shared title is never resolved to a guess.
    pub fn resolve(&self, name: &str) -> Option<Resolved> {
        {
            let sessions = self.sessions.borrow();
            if let Some(entry) = sessions.get(name) {
                return Some(Resolved::Session(Rc::clone(entry)));
            }
            let mut prefixed = sessions
                .iter()
                .filter(|(id, _)| id.starts_with(name))
                .map(|(_, entry)| Rc::clone(entry));
            if let Some(first) = prefixed.next()
                && prefixed.next().is_none()
            {
                return Some(Resolved::Session(first));
            }
            let mut titled = sessions
                .iter()
                .filter(|(_, entry)| entry.descriptor().title.as_deref() == Some(name));
            if let Some((id, entry)) = titled.next() {
                let Some((second, _)) = titled.next() else {
                    return Some(Resolved::Session(Rc::clone(entry)));
                };
                let mut ids: Vec<String> = [id, second]
                    .into_iter()
                    .chain(titled.map(|(id, _)| id))
                    .cloned()
                    .collect();
                ids.sort_unstable();
                return Some(Resolved::SharedTitle(SharedTitle { title: name.to_owned(), ids }));
            }
        }
        self.roots.borrow().get(name).cloned().map(Resolved::Root)
    }

    /// The session the daemon holds whose file is `path`. A session's file has one writer, so a client that
    /// names a held file joins that session instead of opening a second chat on it. The index answers from the
    /// files as they were filed, so each answer is checked against the file the session writes now. A path to an
    /// existing file that the index does not answer for walks the held sessions' files, and files what it finds.
    pub fn held_at_file(&self, path: &Path) -> Option<Rc<SessionEntry>> {
        let writers = self.writers_of(path);
        let entry = writers
            .iter()
            .find(|entry| entry.loaded() || entry.chat_out())
            .or(writers.first())?
            .clone();
        self.file_again(&entry);
        Some(entry)
    }

    /// The held sessions that write the file `path` names, the one with a chat open first. The index answers; a
    /// path to an existing file that no index entry answers for walks the held sessions once.
    fn writers_of(&self, path: &Path) -> Vec<Rc<SessionEntry>> {
        let wanted = FileId::of(path);
        let candidates = self.held_files.borrow().candidates(path);
        let writers: Vec<Rc<SessionEntry>> = candidates
            .iter()
            .filter_map(|id| self.session(id))
            .filter(|entry| writes_file(entry, path, wanted))
            .collect();
        if !writers.is_empty() || wanted.is_none() {
            return writers;
        }
        self.held_unordered()
            .into_iter()
            .filter(|entry| writes_file(entry, path, wanted))
            .collect()
    }

    /// Reserves the session file `path` while a chat is built on it: a second open of the file waits here, then
    /// finds the first one's session. Dropping the guard, or the waiting future, releases it. Two paths are one
    /// file as `writes_file` compares them, matched at each call since a build can create the file.
    async fn reserve_file(&self, path: &Path) -> OwnedMutexGuard<()> {
        self.file_lock(path).lock_owned().await
    }

    /// `reserve_file` without the wait. None while an open is building a chat on the file.
    pub(crate) fn try_reserve_file(&self, path: &Path) -> Option<OwnedMutexGuard<()>> {
        self.file_lock(path).try_lock_owned().ok()
    }

    /// The lock of the session file `path`, made when no reservation of the file is live.
    fn file_lock(&self, path: &Path) -> Arc<Mutex<()>> {
        let mut opening = self.opening.borrow_mut();
        opening.retain(|(_, lock)| lock.strong_count() > 0);
        let wanted = FileId::of(path);
        let reserved = opening
            .iter()
            .find(|(file, _)| spelled(file) == spelled(path) || wanted.is_some() && FileId::of(file) == wanted)
            .and_then(|(_, lock)| lock.upgrade());
        reserved.unwrap_or_else(|| {
            let lock = Arc::new(Mutex::new(()));
            opening.push((path.to_path_buf(), Arc::downgrade(&lock)));
            lock
        })
    }

    /// File `entry` again under the file it writes now.
    fn file_again(&self, entry: &SessionEntry) { self.held_files.borrow_mut().file(entry.id(), entry.descriptor().session_file.as_deref()); }

    /// The lane whose live chat writes the session file `path`, if one does. See `LaneRuntime::lane_holding_file`.
    pub fn lane_holding_file(&self, path: &Path) -> Option<String> {
        self.lanes.lane_holding_file(path)
    }

    /// The lane whose live chat's session id `id` names. See `LaneRuntime::lane_holding_id`.
    pub fn lane_holding_id(&self, id: &str) -> Option<String> {
        self.lanes.lane_holding_id(id)
    }

    /// The session whose file is `path` and whose chat the daemon has open: loaded, or taken out by a
    /// command that runs on it. A session the daemon only lists, unloaded, is not open, so the session
    /// picker's rename and delete go ahead on it.
    pub fn open_at_file(&self, path: &Path) -> Option<Rc<SessionEntry>> {
        self.open_writer(path, None)
    }

    /// The loaded or chat-out held session that writes the file `path` names, other than `except`. It checks every
    /// held session: the index answers only for the spellings it files, and a session filed under another spelling
    /// still writes the file.
    fn open_writer(&self, path: &Path, except: Option<&str>) -> Option<Rc<SessionEntry>> {
        let wanted = FileId::of(path);
        self.held_unordered()
            .into_iter()
            .find(|entry| (entry.loaded() || entry.chat_out()) && except != Some(entry.id()) && writes_file(entry, path, wanted))
    }

    /// After a delete of `path` succeeded, drop the unloaded entry that listed that file and its
    /// descriptor, so no later open adopts the file back and recreates it empty. A loaded entry is
    /// refused before the delete, so only an unloaded one is here. An entry whose chat an adopt is
    /// building is kept too: the build installs its chat on the entry, and unparking it would orphan
    /// that chat, as a prune would (`Registry::loading`).
    pub fn forget_unloaded_at_file(&self, path: &Path) {
        let held = self.held_files.borrow().deleted(path);
        for entry in held.iter().filter_map(|id| self.session(id)) {
            if entry.loaded() || entry.chat_out() || self.loading.borrow().contains_key(entry.id()) {
                continue;
            }
            self.unpark(&entry);
            if let Err(error) = self.descriptors.remove(entry.id()) {
                eprintln!("frank-daemon: session {} descriptor: {error}", entry.id());
            }
        }
    }

    /// Remove the descriptors of unloaded sessions not used within `daemon.sessionRetentionDays`, and
    /// drop each from the held set. The session files stay. A session that owes a handover turn or a
    /// child result is kept, because the next daemon would lose that wake, and so is a session whose
    /// chat is being built. Returns how many left.
    pub fn prune_unloaded(&self) -> io::Result<usize> {
        if self.session_retention_days == 0 {
            return Ok(0);
        }
        const MS_PER_DAY: u64 = 86_400_000;
        let cutoff = now_ms().saturating_sub(self.session_retention_days.saturating_mul(MS_PER_DAY));
        let stale: Vec<Rc<SessionEntry>> = self
            .sessions
            .borrow()
            .values()
            .filter(|entry| {
                let descriptor = entry.descriptor();
                !entry.loaded()
                    && !entry.chat_out()
                    && !self.loading.borrow().contains_key(entry.id())
                    && descriptor.updated_ms < cutoff
                    && !descriptor.cut_turn
                    && !descriptor.children_owed
            })
            .cloned()
            .collect();
        for entry in &stale {
            // Descriptor first: if its removal fails, the entry stays held and no file is orphaned.
            self.descriptors.remove(entry.id())?;
            self.unpark(entry);
        }
        Ok(stale.len())
    }

    /// The session the daemon already runs that `session` names: a session file it holds, or an id
    /// it resolves. A switch onto it joins that session, so a client on another machine names a
    /// held session by its id, where only the daemon's own file path reached it before. A title
    /// several held sessions share is an error that names them.
    pub fn held_named(&self, session: &str) -> Result<Option<Rc<SessionEntry>>, SharedTitle> {
        if names_session_file(session) {
            return Ok(match frank_fs::path_utils::expand_path(session) { Ok(path) => self.held_at_file(&path), Err(_) => self.held_at_file(Path::new(session)) });
        }
        match self.resolve(session) {
            Some(Resolved::Session(entry)) => Ok(Some(entry)),
            Some(Resolved::SharedTitle(shared)) => Err(shared),
            Some(Resolved::Root(_)) | None => Ok(None),
        }
    }

    /// The session a client used most recently, which `Target::Continue` takes.
    pub fn most_recent(&self) -> Option<Rc<SessionEntry>> {
        self.sessions
            .borrow()
            .values()
            .max_by_key(|entry| entry.descriptor().updated_ms)
            .map(Rc::clone)
    }

    /// The session a client used most recently in the project `cwd`, which `Target::Continue`
    /// takes. A session of another project is never continued from here.
    pub fn most_recent_in(&self, cwd: &Path) -> Option<Rc<SessionEntry>> {
        newest_in(self.sessions.borrow().values(), cwd)
    }

    /// Record that every stored root has opened. `send_replace` keeps the value with no receiver
    /// alive, so a request that subscribes later still sees it.
    pub fn mark_roots_opened(&self) {
        self.roots_opened.send_replace(true);
    }

    /// True once every stored root has opened.
    pub fn roots_are_open(&self) -> bool {
        *self.roots_opened.borrow()
    }

    /// Wait until every stored root has opened.
    pub async fn wait_roots_opened(&self) {
        let mut opened = self.roots_opened.subscribe();
        let _ = opened.wait_for(|done| *done).await;
    }

    /// Every session the daemon holds, most recently used first.
    pub fn entries(&self) -> Vec<Rc<SessionEntry>> {
        most_recent_first(self.sessions.borrow().values().cloned().collect())
    }

    /// Every session the daemon holds, in no order. A pass that reads each session on its own (the idle
    /// eviction, the idle exit, the panel's follow) takes this, because `entries` sorts them all first.
    pub fn held_unordered(&self) -> Vec<Rc<SessionEntry>> {
        self.sessions.borrow().values().cloned().collect()
    }

    /// How many sessions the daemon holds, loaded or not. A count reads no session and sorts none.
    pub fn held_count(&self) -> usize {
        self.sessions.borrow().len()
    }

    /// The sessions with a turn queued for a slot, most recently used first, without sorting the rest.
    pub fn queued_entries(&self) -> Vec<Rc<SessionEntry>> {
        most_recent_first(
            self.sessions
                .borrow()
                .values()
                .filter(|entry| entry.queued_at_ms().is_some())
                .cloned()
                .collect(),
        )
    }

    /// The loaded sessions, most recently used first: `entries` without sorting the unloaded ones, which
    /// the agents section and the queue read each tick. The sessions section reads every held one, by `entries`.
    pub fn loaded_entries(&self) -> Vec<Rc<SessionEntry>> {
        most_recent_first(self.sessions.borrow().values().filter(|entry| entry.loaded()).cloned().collect())
    }

    /// Whether a session is compacting now, by an idle claim or a `/compact`. The idle exit waits for it.
    pub fn any_compacting(&self) -> bool {
        self.sessions.borrow().values().any(|entry| entry.compacting())
    }

    /// Whether a session this daemon holds owes itself a wake (`Chat::wake_owed`). The idle exit waits for it.
    pub fn owes_wake(&self) -> bool {
        self.held_unordered()
            .iter()
            .any(|entry| entry.chat().is_some_and(|chat| chat.wake_owed()))
    }

    /// One report row per session: what `Sessions` answers, `frank daemon ps` prints, and the
    /// feed's `sessions` section carries. `lanes`, each lane's parent (for `daemon ps`, else its session)
    /// and state, supplies each session's running child count.
    pub fn sessions<'a>(
        &self,
        lanes: impl IntoIterator<Item = (Option<&'a str>, LaneState)>,
    ) -> Vec<SessionRowView> {
        ps::summaries(self, lanes)
    }

    /// Add a session's entry to the table under its id, filed under the file it names.
    pub(crate) fn park(&self, entry: Rc<SessionEntry>) { self.held_files.borrow_mut().file(entry.id(), entry.descriptor().session_file.as_deref()); self.sessions.borrow_mut().insert(entry.id().to_owned(), entry); self.membership.set(self.membership.get() + 1); }

    /// Drops a parked session from the held set and the file index.
    fn unpark(&self, entry: &SessionEntry) { self.held_files.borrow_mut().remove(entry.id()); self.sessions.borrow_mut().remove(entry.id()); self.membership.set(self.membership.get() + 1); }

    /// Counts every park and unpark. A panel whose last follow saw this count has nothing to change.
    pub fn membership(&self) -> u64 {
        self.membership.get()
    }

    /// Queue a write of the entry's descriptor. A session that saves nothing has no descriptor to
    /// recover from, so nothing is written and it stays in memory only. A failure is logged.
    pub fn persist(&self, entry: &Rc<SessionEntry>) {
        entry.record_choices();
        let descriptor = entry.descriptor();
        if descriptor.session_file.is_some()
            && let Err(error) = self.descriptors.save(&descriptor)
        {
            eprintln!("frank-daemon: session {} descriptor: {error}", descriptor.id);
        }
    }

    /// [`Registry::persist`] for a caller that must not go on unless the descriptor is on disk:
    /// waits for the write and returns its result.
    pub fn persist_checked(&self, entry: &Rc<SessionEntry>) -> io::Result<()> {
        entry.record_choices();
        let descriptor = entry.descriptor();
        if descriptor.session_file.is_some() {
            self.descriptors.save_checked(&descriptor)?;
        }
        Ok(())
    }

    /// Rewrite the entry's descriptor from its chat, and, when the chat now holds a different
    /// session (`/new` or `/switch` through `Rpc`), move the chat and its attached connections to
    /// an entry of the new id. The old session's descriptor stays on disk under its own id. The
    /// returned entry is the one the chat lives in.
    pub fn adopt_identity(&self, entry: &Rc<SessionEntry>) -> Rc<SessionEntry> {
        let Some(hold) = entry.take_chat() else {
            return Rc::clone(entry);
        };
        let moved = {
            let current = entry.descriptor();
            let id = hold.session_id().unwrap_or_else(|| current.id.clone());
            // A title belongs to the session it names: a chat moved to another session starts from that session's own name.
            let kept = (id == current.id).then(|| current.title.clone()).flatten();
            let title = match title_for(&hold, kept.as_deref()) {
                Ok(title) => title,
                Err(error) => {
                    eprintln!("frank-daemon: session {id} title not read: {error:#}");
                    kept
                }
            };
            // The queue is the chat's, which moves with it, so the descriptor takes what the chat holds now.
            // Its mark comes from the same hold, so adoption never persists the moved queues
            // under a stale or absent mark a later restore would seed against.
            let queued_steers_at_last_user = hold.last_user_entry_id();
            let (steer_inputs, follow_up_inputs) = hold.queued_inputs();
            let (queued_steers, queued_steer_images) = entry::split_inputs(steer_inputs);
            let (queued_follow_ups, queued_follow_up_images) = entry::split_inputs(follow_up_inputs);
            Descriptor {
                version: current.version,
                id,
                cwd: current.cwd.clone(),
                agent_dir: current.agent_dir.clone(),
                model: model_selector(&hold),
                session_file: hold.session_file(),
                title,
                profile: hold.profile_override(),
                offline: hold.opened_offline(),
                choices: hold.choices(),
                updated_ms: now_ms(),
                cut_turn: current.cut_turn,
                cut_ask: current.cut_ask,
                cut_reply: current.cut_reply.clone(),
                children_owed: current.children_owed,
                queued_steers,
                queued_steer_images,
                queued_follow_ups,
                queued_follow_up_images,
                queued_steers_at_last_user,
            }
        };
        // `/new` and `/resume` build the chat with a fresh job registry, so the session's journal is attached here, as the chat's first open attaches it. Attaching is idempotent; a loser claimed only conditionally (`carry_runtime`), so reclaiming the winner here restores its generation.
        if let Some(file) = moved.session_file.as_deref()
            && let Some(other) = self.held_at_file(file)
            && !Rc::ptr_eq(&other, entry)
            && (other.loaded() || other.chat_out())
        {
            // Install the winner; when chat_out (`!` run) `other.chat()` is `None` and the loser was never installed, so it holds nothing of the winner's.
            if let Some(chat) = other.chat() { chat.install_session(); }
            return other;
        }
        if !moved.id.is_empty() {
            hold.adopt_jobs_journal(&self.lanes.session_journal_path(&moved.id));
        }
        if moved.id == entry.id() {
            entry.reset_descriptor(moved);
            // The file can change under the same id (a first write joins the file another run of that id wrote),
            // so the entry is filed again under the file it now names; the kept entry is installed before `put_back`.
            self.file_again(entry); hold.install_session();
            hold.put_back();
            self.persist(entry);
            return Rc::clone(entry);
        }
        let next = Rc::new(SessionEntry::new(moved));
        next.put_chat(hold.into_chat());
        // The new session is saved first, with the queue the chat carried. A crash before the old
        // session's copy is cleared restores that input under both sessions, never under neither.
        // It is waited for, so no later save can move it behind the clearing one.
        if let Err(error) = self.persist_checked(&next) {
            eprintln!("frank-daemon: session {} descriptor: {error}", next.id());
        }
        // The chat left this entry with the take, so the entry's flags are released here, as a
        // dropped hold releases them; the entry is no longer listed and its turn is not this call's.
        entry.release_lost_chat(false);
        // The queue moved with the chat to `next`, so the old session's saved copy is cleared, or a restart
        // would restore the same input under both sessions.
        entry.record_queued(Vec::new(), Vec::new(), None);
        self.persist(entry);
        entry.stop_wake();
        entry.move_subscribers_to(&next);
        adopt::follow_approvals(entry, &next);
        self.unpark(entry);
        self.park(Rc::clone(&next));
        next
    }

    /// The turns the daemon accepted and has not finished: running now, or waiting for a slot.
    /// A drain waits on this.
    pub fn running_turns(&self) -> usize {
        self.sessions
            .borrow()
            .values()
            .filter(|entry| entry.running() || entry.queued())
            .count()
    }

    /// `running_turns` less the parked ones: what a reload's drain waits on. A queued turn stays
    /// counted, even behind parked turns that hold every slot: its prompt is only in memory until
    /// it runs, so a handover while it waits loses it.
    pub(super) fn unparked_turns(&self) -> usize {
        self.running_turns() - self.parked_turns()
    }

    /// The running turns parked before their next model request by a reload's drain.
    pub(crate) fn parked_turns(&self) -> usize {
        self.sessions.borrow().values().filter(|entry| entry.running() && entry.parked()).count()
    }

    /// The lanes the daemon has running, suspended ones aside.
    pub fn lanes_in_flight(&self) -> usize {
        self.lanes.lanes_in_flight()
    }

    /// Everything the daemon still owes: its turns and its lanes in flight, as one number. The
    /// drain and the idle exit read this rather than the turn count alone, so a restart or a
    /// reinstall waits for a running lane instead of dropping it.
    pub fn in_flight(&self) -> usize {
        self.running_turns() + self.lanes_in_flight()
    }

    /// Keep a turn task's handle, so a drain waits for it.
    pub fn track(&self, handle: JoinHandle<()>) {
        self.run_joiner.push(handle);
    }

    /// Wait for the tracked turn tasks, for at most `deadline`, then give aborted ones `abort_grace`.
    pub async fn join(&self, deadline: Duration, abort_grace: Duration) {
        self.run_joiner.join(deadline, abort_grace).await;
    }

    /// Stop admitting work. A connection that arrives during a drain is still answered, but a
    /// `Prompt` on it is refused, and so is a lane spawn.
    pub fn begin_stop(&self) {
        self.stopping.set(true);
        self.lanes.begin_stop();
    }

    /// Refuse new turns while a reload drains, and park each running chat turn before its next
    /// model request: the handover cuts it there and the new image resumes it. Lanes stay admitted
    /// (`LaneRuntime` is not stopped): the handover that follows lists every running lane and the
    /// new image resumes each, so a child a running lane spawns during the wait is listed with the
    /// rest instead of refused. A stop already in force parks nothing, since it waits on its turns.
    pub fn begin_reload_drain(&self) {
        if !self.stopping.replace(true) {
            self.reload_drain.send_replace(true);
        }
    }

    /// Let every turn a reload's drain parked send its request.
    pub(super) fn release_request_holds(&self) {
        self.reload_drain.send_replace(false);
    }

    /// Admit work again. The pair of [`Self::begin_stop`] for a handover whose lane list did not
    /// land: the daemon stays up, so the stop must not stick.
    pub fn clear_stop(&self) {
        self.stopping.set(false);
        self.release_request_holds();
        self.lanes.clear_stop();
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.get()
    }

    pub(crate) fn set_drain_released_jobs(&self, released: bool) {
        self.drain_released_jobs.set(released);
    }

    /// Whether this drain released a plain job it did not owe, so the stop must exit without
    /// dropping the runtime.
    pub(crate) fn drain_released_jobs(&self) -> bool {
        self.drain_released_jobs.get()
    }

    /// The lane runtime, so the drain can cancel the lanes a timeout left.
    pub(crate) fn lanes(&self) -> &Rc<LaneRuntime> {
        &self.lanes
    }

    /// Drop every chat idle longer than `daemon.sessionIdleEvictSecs`. Returns how many left
    /// memory.
    pub fn evict_idle(&self) -> usize {
        idle_evict::evict_idle(self)
    }

    pub fn idle_evict_secs(&self) -> u64 {
        self.idle_evict_secs
    }

    /// The session a `Steer` or `Cancel` addresses: the named one, else the connection's bound
    /// one.
    pub fn addressed(&self, named: Option<&str>, bound: Option<&str>) -> anyhow::Result<Rc<SessionEntry>> {
        steer::addressed(self, named, bound)
    }

    /// Queue `text` on the addressed session's running turn.
    pub fn steer(&self, named: Option<&str>, bound: Option<&str>, text: &str, client_id: Option<&str>, force: bool) -> anyhow::Result<()> {
        steer::steer(self, named, bound, text, client_id, force)
    }

    /// The caps a steer is held to, which a steer during a compaction is checked against.
    pub fn steer_caps(&self) -> SteerCaps {
        self.lanes.steer_caps()
    }

    /// End the addressed session's turn as the user's stop. A session with no turn is left alone, so a
    /// cancel that arrives after a turn ended is not an error.
    pub fn cancel(&self, named: Option<&str>, bound: Option<&str>) -> anyhow::Result<()> {
        self.addressed(named, bound)?.user_stop();
        Ok(())
    }

    /// Refuse new turns, let the admitted ones finish within `cap`, then end whatever is left.
    pub async fn shutdown(&self, cap: Duration, grace: Duration, abort_grace: Duration) -> Settled {
        shutdown::shutdown(self, cap, grace, abort_grace).await
    }

    pub(crate) fn roots(&self) -> std::cell::Ref<'_, RootRegistry> {
        self.roots.borrow()
    }

    /// Registers (or reuses) the standing chat root for a project folder and opens its session,
    /// sending no prompt. Only an explicit `start_chat` request calls this.
    pub(crate) async fn start_project_chat(
        &self,
        cwd: &Path,
        profile: &str,
    ) -> anyhow::Result<String> {
        let canonical = std::fs::canonicalize(cwd)
            .with_context(|| format!("project folder {} does not exist", cwd.display()))?;
        if !canonical.is_dir() {
            anyhow::bail!("project path {} is not a directory", canonical.display());
        }
        let taken: Vec<String> = self
            .sessions
            .borrow()
            .values()
            .filter(|entry| {
                let cwd = &entry.descriptor().cwd;
                std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.clone()) != canonical
            })
            .map(|entry| entry.id().to_owned())
            .collect();
        let (label, created, fresh) = {
            let roots_path = self.roots_path.clone();
            let canonical = canonical.clone();
            let profile = profile.to_owned();
            tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let _lock = frank_config::roots::lock_roots(&roots_path)?;
                let mut fresh = RootRegistry::load(&roots_path)?;
                let (label, created) = match fresh.chat_for_cwd(&canonical) {
                    Some(spec) => (spec.label.clone(), false),
                    None => {
                        let label = fresh.unique_chat_label(&canonical, &taken);
                        fresh.add(RootSpec {
                            label: label.clone(),
                            cwd: canonical.clone(),
                            profile,
                            session_id: Some(label.clone()),
                        })?;
                        fresh.save(&roots_path)?;
                        (label, true)
                    }
                };
                Ok((label, created, fresh))
            })
            .await
            .context("project chat root update task failed")??
        };
        *self.roots.borrow_mut() = fresh;
        let entry = match self.open_root_for(&label, None, Some(profile)).await {
            Ok(entry) => entry,
            Err(error) => {
                if created {
                    let roots_path = self.roots_path.clone();
                    let cleanup_label = label.clone();
                    let cleanup = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                        let _lock = frank_config::roots::lock_roots(&roots_path)?;
                        let mut fresh = RootRegistry::load(&roots_path)?;
                        if fresh
                            .get(&cleanup_label)
                            .is_some_and(|spec| spec.cwd == canonical)
                        {
                            fresh.remove(&cleanup_label)?;
                            fresh.save(&roots_path)?;
                        }
                        Ok(fresh)
                    })
                    .await;
                    match cleanup {
                        Ok(Ok(fresh)) => *self.roots.borrow_mut() = fresh,
                        Ok(Err(cleanup_error)) => {
                            return Err(error.context(format!(
                                "also failed to remove root {label} after refused chat open: {cleanup_error:#}"
                            )));
                        }
                        Err(join_error) => {
                            return Err(error.context(format!(
                                "also failed to remove root {label} after refused chat open: {join_error}"
                            )));
                        }
                    }
                }
                return Err(error);
            }
        };
        Ok(entry.id().to_owned())
    }
}

/// The model as `provider/id`, the selector `Open` and `adopt` pass back to `Chat::new_in`. A bare
/// id is ambiguous once two providers carry the same row, and the reopen path resolves a selector.
fn model_selector(chat: &Chat) -> String {
    format!("{}/{}", chat.provider(), chat.model_id())
}

/// The title a session shows, picked in this order: a `/name` the user set or a compaction's
/// session name, then the title the index already holds, then the first prompt. A later `/name`
/// therefore replaces the held title.
fn title_for(chat: &Chat, current: Option<&str>) -> anyhow::Result<Option<String>> {
    pick_title(chat.session_name(), current, || first_prompt_title(chat))
}

/// The first of `named`, `held` and `first_prompt` that is not blank.
fn pick_title(
    named: Option<String>,
    held: Option<&str>,
    first_prompt: impl FnOnce() -> anyhow::Result<Option<String>>,
) -> anyhow::Result<Option<String>> {
    if let Some(name) = named.filter(|name| !name.trim().is_empty()) {
        return Ok(Some(name));
    }
    if let Some(name) = held.filter(|name| !name.trim().is_empty()) {
        return Ok(Some(name.to_owned()));
    }
    first_prompt()
}

/// The session's first prompt, one line, at most 60 characters.
fn first_prompt_title(chat: &Chat) -> anyhow::Result<Option<String>> {
    let Some(Message::User(user)) = chat.first_user_message()? else {
        return Ok(None);
    };
    let prompt = match user.content {
        UserMessageContent::Text(text) => text,
        UserMessageContent::Blocks(blocks) => blocks
            .into_iter()
            .filter_map(|block| match block {
                UserContent::Text(text) => Some(text.text),
                UserContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
    };
    let Some(line) = frank_runtime::own_text(&prompt).lines().next().map(str::trim) else {
        return Ok(None);
    };
    if line.is_empty() {
        return Ok(None);
    }
    let mut title = line.chars().take(60).collect::<String>();
    if line.chars().count() > 60 {
        title.push('…');
    }
    Ok(Some(title))
}

/// The most recently used saved session of `entries` whose project is `cwd`. A `--no-session` chat has no
/// file and is never continued.
fn newest_in<'a>(entries: impl Iterator<Item = &'a Rc<SessionEntry>>, cwd: &Path) -> Option<Rc<SessionEntry>> {
    entries
        .filter(|entry| entry.descriptor().cwd == cwd && entry.descriptor().session_file.is_some())
        .max_by_key(|entry| entry.descriptor().updated_ms)
        .map(Rc::clone)
}

fn most_recent_first(mut entries: Vec<Rc<SessionEntry>>) -> Vec<Rc<SessionEntry>> {
    entries.sort_by(|left, right| {
        right
            .descriptor()
            .updated_ms
            .cmp(&left.descriptor().updated_ms)
            .then_with(|| left.id().cmp(right.id()))
    });
    entries
}

/// Whether `entry` writes the file `path` names now, `wanted` being that file's identity: the same file, or, when
/// neither exists, the same path as spelled. A held session's file that was deleted is found by the path it had.
fn writes_file(entry: &SessionEntry, path: &Path, wanted: Option<FileId>) -> bool {
    let descriptor = entry.descriptor();
    let Some(file) = descriptor.session_file.as_deref() else {
        return false;
    };
    match (wanted, FileId::of(file)) {
        (Some(wanted), Some(written)) => wanted == written,
        (None, None) => spelled(path) == spelled(file),
        _ => false,
    }
}
