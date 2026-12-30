//! The todo list a session keeps: its phases and tasks, the phase list a todo result carries in
//! its details, and the sidecar file that holds the list beside its session file.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::{Context, Result, bail};
use frank_tool_api::todo::{TodoItem, TodoPhase, TodoStatus};
use frank_types::now_ms;
use serde::{Deserialize, Serialize};

use super::entries::SessionHeader;

/// The live todo list of one session. The `todo` tool writes it and the stop-time reminder reads it,
/// so both see the same phases; a clone shares the list. It also says whose list it is, a lane's
/// or a root chat's, fixed when the list is made: rebuilds carry the list, so none asks again.
#[derive(Clone, Default)]
pub struct TodoList {
    phases: Arc<Mutex<Vec<TodoPhase>>>,
    lane: bool,
    loaded: Arc<OnceLock<()>>,
    seen: Arc<Mutex<SeenItems>>,
}

/// The shared root list's items one chat knows of, from its last read of the list and its own
/// calls since: each task's text, with the time it was added when the list records one. The same
/// text under another time was added again by another chat.
type SeenItems = BTreeMap<String, Option<u64>>;

impl TodoList {
    /// The empty list of a chat being built, and the one place that decides whether that chat is
    /// a lane: the build says so (`built_as_lane`: a lane spec, or a `/new` replacing a lane), or
    /// the session it opens has a lane's header, which is all a saved session file has to say.
    pub fn for_chat(built_as_lane: bool, header: &SessionHeader) -> Self {
        Self { lane: built_as_lane || header.is_lane(), ..Self::default() }
    }

    /// Whether this is a lane's list, which never touches the shared root or workspace store.
    pub fn is_lane(&self) -> bool {
        self.lane
    }

    /// A copy of the phases as they stand.
    pub fn phases(&self) -> Vec<TodoPhase> {
        self.phases.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Replaces the phases: the todo tool after an op that applied cleanly, and a session build.
    pub fn replace(&self, phases: Vec<TodoPhase>) {
        *self.phases.lock().unwrap_or_else(PoisonError::into_inner) = phases;
    }

    /// Records that a session build loaded this list; `true` when an earlier build already had.
    pub fn mark_loaded(&self) -> bool {
        self.loaded.set(()).is_err()
    }

    /// Records what the shared root list held when a session build read it, so a later `init` can
    /// tell an old item from one another chat added since.
    pub fn mark_seen(&self, shared: &TodoStore) {
        let seen = shared
            .phases
            .iter()
            .flat_map(|phase| &phase.tasks)
            .map(|task| (task.content.clone(), shared.added.get(&task.content).copied()))
            .collect();
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = seen;
    }
}

/// The lock file beside the root store, `<agent_dir>/root-todo.json.lock`: the flock two root
/// chats share when they re-read, apply and write the carried list in sequence.
fn root_lock_path(file: &Path) -> PathBuf {
    let mut name = file.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    file.with_file_name(name)
}

/// An exclusive flock on [`root_lock_path`], released when it drops. Windows has no flock and
/// no second root chat: the guard is inert there, so the update keeps its order but no lock.
struct RootLock(Option<File>);

impl RootLock {
    fn acquire(file: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            if let Some(parent) = file.parent() { frank_fs::durable_write::create_dir_all_private(parent)?; }
            let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(root_lock_path(file)).with_context(|| format!("opening root todo lock {}", file.display()))?;
            // SAFETY: flock reads no memory; the descriptor stays open until this guard drops.
            let result = unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) };
            if result != 0 { return Err(std::io::Error::last_os_error()).with_context(|| format!("locking root todo {}", file.display())); }
            Ok(Self(Some(lock)))
        }
        #[cfg(not(unix))]
        { let _ = file; Ok(Self(None)) }
    }
}

#[cfg(unix)]
impl Drop for RootLock {
    fn drop(&mut self) {
        if let Some(file) = &self.0 {
            // SAFETY: flock reads no memory; the descriptor is open until it drops after this.
            unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(file), libc::LOCK_UN); }
        }
    }
}

/// Where the task with this exact content is, as `(phase, task)`.
pub fn find_task(phases: &[TodoPhase], content: &str) -> Option<(usize, usize)> {
    phases.iter().enumerate().find_map(|(p, phase)| {
        phase
            .tasks
            .iter()
            .position(|task| task.content == content)
            .map(|t| (p, t))
    })
}

/// The index of the phase `name`, appended empty when there is none.
pub fn phase_index(phases: &mut Vec<TodoPhase>, name: &str) -> usize {
    phases.iter().position(|phase| phase.name == name).unwrap_or_else(|| {
        phases.push(TodoPhase {
            name: name.to_owned(),
            tasks: Vec::new(),
        });
        phases.len() - 1
    })
}

pub fn is_open(status: TodoStatus) -> bool {
    matches!(status, TodoStatus::Pending | TodoStatus::InProgress)
}

pub fn is_closed(status: TodoStatus) -> bool {
    matches!(status, TodoStatus::Completed | TodoStatus::Abandoned)
}

/// How [`TodoStore::fold_file`] applies one call to the shared root list.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fold {
    /// Only what the call changed.
    Change,
    /// `rm`: what the call changed, and an item it removed leaves the shared list too.
    Remove,
    /// `init`: the chat's new list replaces the shared one, except for the items the chat does not
    /// know of.
    Replace,
}

/// The shared list after an `init` turned a chat's own list from `before` into `after`: all of
/// `after`, then each shared item another chat added since this one read the list (`seen`) or
/// reopened after this one closed it, under its own phase name. An item with no time that `seen`
/// lacks is known when the chat holds it: the chat's first call wrote it to a missing file.
fn replace_list(shared: &TodoStore, before: &[TodoPhase], after: &[TodoPhase], seen: &SeenItems) -> Vec<TodoPhase> {
    let mut merged = after.to_vec();
    for phase in &shared.phases {
        for task in &phase.tasks {
            let held = find_task(before, &task.content).map(|(p, t)| &before[p].tasks[t]);
            let reopened = held.is_some_and(|old| is_closed(old.status)) && !is_closed(task.status);
            let added = shared.added.get(&task.content).copied();
            let known = match seen.get(&task.content) {
                Some(time) => *time == added,
                None => held.is_some() && added.is_none(),
            };
            if (reopened || !known) && find_task(after, &task.content).is_none() {
                let p = phase_index(&mut merged, &phase.name);
                merged[p].tasks.push(task.clone());
            }
        }
    }
    merged
}

/// Folds what one call changed in a chat's own list (`before` to `after`) into the shared list.
/// Items are matched by exact content and phases by name; an item the call did not change stays
/// as the shared list has it. An item that left the chat's list leaves the shared one when the
/// call is `rm` (`removing`), or when the chat's old copy was closed and the shared copy is
/// closed too. An item the shared list no longer holds was removed there, so a change to the chat's
/// old copy brings it back only when the call reopens it.
fn fold_change(shared: &mut Vec<TodoPhase>, before: &[TodoPhase], after: &[TodoPhase], removing: bool) {
    for old in before.iter().flat_map(|phase| &phase.tasks) {
        if find_task(after, &old.content).is_none()
            && let Some((p, t)) = find_task(shared, &old.content)
            && (removing || (is_closed(old.status) && is_closed(shared[p].tasks[t].status)))
        {
            shared[p].tasks.remove(t);
        }
    }
    // A phase the call dropped goes once it holds nothing.
    let named = |list: &[TodoPhase], name: &str| list.iter().any(|phase| phase.name == name);
    shared.retain(|phase| !phase.tasks.is_empty() || !named(before, &phase.name) || named(after, &phase.name));
    for phase in after {
        for task in &phase.tasks {
            let old: Option<&TodoItem> = find_task(before, &task.content).map(|(p, t)| &before[p].tasks[t]);
            if old == Some(task) {
                continue;
            }
            // A move between open statuses (the automatic promotion) never reopens, re-adds, or overwrites a shared item that is not open.
            let reshuffle = old.is_some_and(|old| is_open(old.status)) && is_open(task.status);
            match find_task(shared, &task.content) {
                Some((p, t)) if !(reshuffle && !is_open(shared[p].tasks[t].status)) => {
                    shared[p].tasks[t] = task.clone();
                }
                None if old.is_none_or(|old| is_closed(old.status) && is_open(task.status)) => {
                    let p = phase_index(shared, &phase.name);
                    shared[p].tasks.push(task.clone());
                }
                _ => {}
            }
        }
    }
}

/// The todo sidecar of a session: the session path with its extension replaced by `todo.json`.
/// Source: earlier Frank release crates/frank_session/src/todo_sidecar.rs (`todo_sidecar_path_for_session`).
pub fn sidecar_path(session: &Path) -> PathBuf {
    session.with_extension(SIDECAR_EXTENSION)
}

/// The workspace todo file: `<cwd>/.frank/todo.json`, which a new session in the same repo resumes from.
pub fn workspace_path(cwd: &Path) -> PathBuf {
    cwd.join(".frank").join("todo.json")
}

/// The root todo file: `<agent_dir>/root-todo.json`, beside [`workspace_path`]'s role for the
/// workspace. The shared root list belongs to a standing root chat (a root chat named in
/// `todo.standingChats`): a new standing session resumes from it whatever its cwd. An ordinary root
/// chat, or a root registered with `frank roots`, owns its list by its session and never reads it,
/// and a lane session never reads or writes it, so neither inherits or overwrites the standing list.
pub fn root_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("root-todo.json")
}

const SIDECAR_EXTENSION: &str = "todo.json";

const SIDECAR_VERSION: u32 = 1;

/// A phase list persisted beside a session file, so a resumed session keeps its todo list.
#[derive(Clone, PartialEq)]
pub struct TodoStore {
    phases: Vec<TodoPhase>,
    /// When each task was added, in milliseconds since the epoch, by its text. Only the root store
    /// records it, and a list written before it did holds tasks with no time.
    added: BTreeMap<String, u64>,
}

/// What [`TodoStore::clear_file`] did.
pub struct Cleared {
    /// The items it removed.
    pub count: usize,
    /// The items an age limit could not judge, because the list records no time for them. They stay.
    pub undated: usize,
    /// The copy of the list as it was; `None` when nothing was removed.
    pub backup: Option<PathBuf>,
}

impl TodoStore {
    pub fn new(phases: Vec<TodoPhase>) -> Self {
        Self { phases, added: BTreeMap::new() }
    }

    pub fn phases(&self) -> &[TodoPhase] {
        &self.phases
    }

    /// Writes the list beside `session`, atomically: a reader sees the old file or the new one.
    /// The session file need not exist yet, so its directory is made.
    pub fn save_to(&self, session: &Path) -> Result<()> {
        if let Some(dir) = session.parent() {
            frank_fs::durable_write::create_dir_all_private(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        self.save_file(&sidecar_path(session))
    }

    /// Folds the change one call made to a root chat's own `list` (`before` to `after`) into the root
    /// store `file`, re-read under its flock so two root chats each build on what the other left.
    /// A missing file takes all of `after`; an empty one was cleared, and takes only the change. An
    /// unreadable or unparsable file is an error and nothing is written. A replacement that drops
    /// an item writes a backup first. `workspace`, when given, is written only after `file` is
    /// published, and a workspace failure restores `file` to its prior contents.
    pub fn fold_file(file: &Path, workspace: Option<&Path>, before: &[TodoPhase], after: &[TodoPhase], fold: Fold, list: &TodoList) -> Result<()> {
        let _lock = RootLock::acquire(file)?;
        let existing = Self::load_file(file)?;
        let mut seen = list.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let phases = match &existing {
            Some(shared) if fold == Fold::Replace => replace_list(shared, before, after, &seen),
            Some(shared) => {
                let mut merged = shared.phases.clone();
                fold_change(&mut merged, before, after, fold == Fold::Remove);
                merged
            }
            None => after.to_vec(),
        };
        let mut added = existing.as_ref().map(|shared| shared.added.clone()).unwrap_or_default();
        added.retain(|content, _| find_task(&phases, content).is_some());
        let now = now_ms();
        let listed: Vec<&TodoItem> = after
            .iter()
            .flat_map(|phase| &phase.tasks)
            .filter(|task| fold == Fold::Replace || find_task(before, &task.content).is_none())
            .collect();
        added.extend(listed.iter().map(|task| (task.content.clone(), now)));
        let store = Self { phases, added };
        if existing.as_ref() == Some(&store) { return Ok(()); }
        if let Some(workspace) = workspace { Self::check_writable(workspace)?; }
        if fold == Fold::Replace
            && let Some(shared) = &existing
            && shared.phases.iter().flat_map(|phase| &phase.tasks).any(|task| find_task(&store.phases, &task.content).is_none())
        {
            shared.back_up(file)?;
        }
        store.save_file(file)?;
        if let Some(workspace) = workspace
            && let Err(error) = store.save_file(workspace)
        {
            let restored = match &existing {
                Some(previous) => previous.save_file(file),
                None => fs::remove_file(file).map_err(anyhow::Error::from),
            };
            if let Err(restore) = restored {
                bail!("{error:#}; restoring {} failed: {restore:#}", file.display());
            }
            return Err(error);
        }
        seen.extend(listed.iter().map(|task| (task.content.clone(), Some(now))));
        Ok(())
    }

    /// Removes items from the root store `file` under its flock: every item, only those in `phase`,
    /// and only those added before `added_before` (milliseconds since the epoch), as given. The list
    /// as it was is written beside `file` first. With nothing to remove, the list is not written.
    /// The emptied file stays: a missing one would let a new chat resume the workspace list.
    pub fn clear_file(file: &Path, phase: Option<&str>, added_before: Option<u64>) -> Result<Cleared> {
        let mut cleared = Cleared { count: 0, undated: 0, backup: None };
        // Before the lock, whose file would otherwise be made beside a list that does not exist.
        if Self::load_file(file)?.is_none() { return Ok(cleared); }
        let _lock = RootLock::acquire(file)?;
        let Some(shared) = Self::load_file(file)? else { return Ok(cleared); };
        let mut store = shared.clone();
        store.phases.retain_mut(|held| {
            if phase.is_some_and(|name| name != held.name) { return true; }
            held.tasks.retain(|task| {
                let keep = match (added_before, shared.added.get(&task.content)) {
                    (None, _) => false,
                    (Some(limit), Some(added)) => *added >= limit,
                    (Some(_), None) => {
                        cleared.undated += 1;
                        true
                    }
                };
                if !keep { cleared.count += 1; }
                keep
            });
            !held.tasks.is_empty()
        });
        if cleared.count == 0 { return Ok(cleared); }
        let phases = &store.phases;
        store.added.retain(|content, _| find_task(phases, content).is_some());
        cleared.backup = Some(shared.back_up(file)?);
        store.save_file(file)?;
        Ok(cleared)
    }

    /// Writes this list beside `file` as `<file name>.bak-<UTC time>` and returns that path. The
    /// caller holds the flock, so no two backups share a time.
    fn back_up(&self, file: &Path) -> Result<PathBuf> {
        let mut name = file.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".bak-{}", chrono::Utc::now().format("%Y%m%dT%H%M%S%.6fZ")));
        let backup = file.with_file_name(name);
        self.save_file(&backup)?;
        Ok(backup)
    }

    /// Refuses a non-regular `file` (a link or a FIFO) before it can be written: `fold_file`
    /// checks its workspace target before publishing the root file, so a refusal leaves it unpublished.
    pub fn check_writable(file: &Path) -> Result<()> {
        match fs::symlink_metadata(file) {
            Ok(meta) if meta.is_file() => Ok(()),
            Ok(_) => bail!("{} is not a regular file", file.display()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("checking {}", file.display())),
        }
    }

    /// Writes the list to `file`, atomically: a reader sees the old file or the new one.
    pub fn save_file(&self, file: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(&SidecarWrite {
            version: SIDECAR_VERSION,
            phases: &self.phases,
            added: (!self.added.is_empty()).then_some(&self.added),
        })
        .context("encoding todo sidecar")?;
        frank_fs::durable_write::durable_write_private(file, &bytes)
    }

    /// Reads the list beside `session`. `None` when there is no sidecar; a blank file is an empty
    /// list.
    /// Source: earlier Frank release crates/frank_session/src/todo_sidecar.rs (`read_todo_snapshot_path`).
    pub fn load_from(session: &Path) -> Result<Option<Self>> {
        Self::load_file(&sidecar_path(session))
    }

    /// Reads the list in `path`. `None` when the file is missing; a blank file is an empty list.
    pub fn load_file(path: &Path) -> Result<Option<Self>> {
        // Reject a symlink or non-regular file (a FIFO would block a plain read) before reading.
        let Some(raw) = frank_fs::durable_write::read_private_regular(path)
            .with_context(|| format!("reading {}", path.display()))?
        else {
            return Ok(None);
        };
        if raw.iter().all(u8::is_ascii_whitespace) {
            return Ok(Some(Self::new(Vec::new())));
        }
        let file: SidecarRead =
            serde_json::from_slice(&raw).with_context(|| format!("parsing {}", path.display()))?;
        if file.version != SIDECAR_VERSION {
            bail!(
                "unsupported todo sidecar version {} in {}",
                file.version,
                path.display()
            );
        }
        Ok(Some(Self { phases: file.phases, added: file.added }))
    }
}

#[derive(Serialize)]
struct SidecarWrite<'a> {
    version: u32,
    phases: &'a [TodoPhase],
    #[serde(skip_serializing_if = "Option::is_none")]
    added: Option<&'a BTreeMap<String, u64>>,
}

#[derive(Deserialize)]
struct SidecarRead {
    version: u32,
    phases: Vec<TodoPhase>,
    #[serde(default)]
    added: BTreeMap<String, u64>,
}
