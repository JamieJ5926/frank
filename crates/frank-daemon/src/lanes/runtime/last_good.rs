//! The settings last read for each project, which a start in that project uses while a settings file
//! does not load. A project the daemon never read has none, so its start is refused with the load
//! error; no start goes on with the global layer alone. The seat-refresh tick reads a directory's
//! files again when they move, and a running parent's `task` call takes the same answer.

use super::*;
use frank_runtime::generation::{publish_last_loaded, reread_setup, settings_files_stamp};

/// The settings of one directory as last read from its files, before any lane's profile is laid over
/// them, so a lane takes the profile it names and no other lane's.
pub(super) struct Read {
    setup: Arc<Setup>,
    /// The settings files' stamp at the last poll of them; `None` until the first poll.
    stamp: Option<(SystemTime, SystemTime)>,
    /// The checkout `dir` was in when it was kept, worked out once then. `last_in` compares it and checks
    /// again only the entry it picks.
    checkout: Option<Checkout>,
}

/// Shared with the blocking threads that poll the files and answer a running parent.
pub(super) type ReadSettings = Arc<Mutex<BTreeMap<PathBuf, Read>>>;

/// The map of `daemon`'s own directory, published as this process's owner of what loaded last.
pub(super) fn read_settings(daemon: &Arc<Setup>) -> ReadSettings {
    let read = ReadSettings::default();
    let checkout = checkout_of(&daemon.cwd);
    lock(&read).insert(daemon.cwd.clone(), Read { setup: Arc::clone(daemon), stamp: None, checkout });
    let held = Arc::clone(&read);
    publish_last_loaded(move |cwd| last_in(&held, None, cwd));
    read
}

fn lock(read: &ReadSettings) -> std::sync::MutexGuard<'_, BTreeMap<PathBuf, Read>> {
    read.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads again each directory whose settings files moved since the last poll, on the calling thread.
/// A file that does not load leaves what was read before.
pub(super) fn reread_moved(read: &ReadSettings) {
    let held: Vec<_> = lock(read)
        .iter()
        .map(|(dir, held)| (dir.clone(), Arc::clone(&held.setup), held.stamp))
        .collect();
    for (dir, setup, seen) in held {
        // Taken before the read, so a write during it is read again at the next poll.
        let stamp = Some(settings_files_stamp(&setup));
        if stamp == seen || !dir.is_dir() {
            continue;
        }
        let next = reread_setup(&setup).ok().map(Arc::new);
        // A start that read the directory meanwhile holds something newer.
        if let Some(held) = lock(read).get_mut(&dir).filter(|held| Arc::ptr_eq(&held.setup, &setup)) {
            held.stamp = stamp;
            if let Some(next) = next {
                held.setup = next;
            }
        }
    }
}

/// The settings last read for `cwd`'s project: those of `cwd` itself, else those of the same
/// directory in another checkout of its repository, the main checkout first. `daemon`, the
/// daemon's own generation, counts as a read of its directory.
pub(super) fn last_in(read: &ReadSettings, daemon: Option<&Arc<Setup>>, cwd: &Path) -> Option<Arc<Setup>> {
    last_checked(read, daemon, cwd).0
}

/// [`last_in`], also returning `cwd`'s checkout as it was worked out, so a caller that keeps `cwd` does not walk it again.
pub(super) fn last_checked(read: &ReadSettings, daemon: Option<&Arc<Setup>>, cwd: &Path) -> (Option<Arc<Setup>>, Option<Checkout>) {
    // Copied out with each entry's checkout as it was kept: a start must not wait on the map.
    let mut known: Vec<(PathBuf, Arc<Setup>, Option<Checkout>)> = lock(read)
        .iter()
        .map(|(dir, held)| (dir.clone(), Arc::clone(&held.setup), held.checkout.clone()))
        .collect();
    if let Some((_, setup, checkout)) = known.iter().find(|(dir, ..)| dir == cwd) {
        return (Some(Arc::clone(setup)), checkout.clone());
    }
    if let Some(daemon) = daemon {
        if daemon.cwd == cwd {
            return (Some(Arc::clone(daemon)), None);
        }
        let checkout = known
            .iter()
            .find(|(dir, ..)| *dir == daemon.cwd)
            .map_or_else(|| checkout_of(&daemon.cwd), |(_, _, checkout)| checkout.clone());
        known.push((daemon.cwd.clone(), Arc::clone(daemon), checkout));
    }
    let Some(asked) = checkout_of(cwd) else {
        return (None, None);
    };
    // The main checkout's entry first, then another worktree's: the first one still in `asked`'s checkout wins.
    let mut candidates: Vec<(PathBuf, Arc<Setup>, bool)> = known
        .into_iter()
        .filter_map(|(dir, setup, checkout)| {
            let found = checkout?;
            (found.common == asked.common && found.inside == asked.inside).then_some((dir, setup, found.main))
        })
        .collect();
    candidates.sort_by_key(|(_, _, main)| !*main);
    // Only the entry picked is checked again: a folder moved or lost its `.git` since it was kept gets no settings.
    let found = candidates.into_iter().find_map(|(dir, setup, main)| {
        let now = checkout_of(&dir)?;
        (now.common == asked.common && now.inside == asked.inside && now.main == main).then_some(setup)
    });
    (found, Some(asked))
}

/// A folder's settings as the start's warm-up answered them. `answer` is `None` when the folder's read failed:
/// the check then reads it again and refuses it with the same words.
pub(super) struct Warmed {
    dir: PathBuf,
    answer: Option<Arc<Setup>>,
}

/// Git's own entry in a checkout, the directory or the linked worktree's file.
const GIT_ENTRY: &str = ".git";

/// Where a directory sits in its repository: the common git directory, the directory's path inside
/// its checkout, and whether that checkout is the main one.
#[derive(Clone)]
pub(super) struct Checkout {
    common: PathBuf,
    inside: PathBuf,
    main: bool,
}

/// The checkout holding `dir`. A linked worktree counts only when the two sides of git's registration
/// name each other, so a directory cannot claim another repository by writing its own `.git` file.
fn checkout_of(dir: &Path) -> Option<Checkout> {
    let dir = dir.canonicalize().ok()?;
    let top = dir.ancestors().find(|level| level.join(GIT_ENTRY).symlink_metadata().is_ok())?;
    let inside = dir.strip_prefix(top).ok()?.to_path_buf();
    let dot_git = top.join(GIT_ENTRY);
    let kind = dot_git.symlink_metadata().ok()?;
    if kind.is_dir() {
        return Some(Checkout { common: dot_git, inside, main: true });
    }
    if !kind.is_file() {
        return None;
    }
    let gitfile = std::fs::read_to_string(&dot_git).ok()?;
    let admin = top.join(gitfile.trim_end().strip_prefix("gitdir: ")?).canonicalize().ok()?;
    let back = std::fs::read_to_string(admin.join("gitdir")).ok()?;
    if admin.join(back.trim()).canonicalize().ok()? != dot_git.canonicalize().ok()? {
        return None;
    }
    let worktrees = admin.parent()?;
    if worktrees.file_name()? != "worktrees" {
        return None;
    }
    Some(Checkout { common: worktrees.parent()?.to_path_buf(), inside, main: false })
}

/// Keeps `setup`, read from `cwd`'s files just now, for a later start while a file does not load.
/// It stats every kept directory, so a caller on the runtime thread must not run it on a slow volume:
/// the start paths run it on a blocking thread.
pub(super) fn keep_read(read: &ReadSettings, cwd: &Path, setup: Arc<Setup>, checkout: Option<Checkout>) {
    // The stats run without the lock, so a start waiting on the map is not held behind a slow volume.
    let dirs: Vec<PathBuf> = lock(read).keys().cloned().collect();
    let gone: Vec<PathBuf> = dirs.into_iter().filter(|dir| !dir.is_dir()).collect();
    let mut read = lock(read);
    for dir in &gone {
        read.remove(dir);
    }
    read.insert(cwd.to_path_buf(), Read { setup, stamp: None, checkout });
}

impl LaneRuntime {
    /// Drop the settings last read for `cwd` once the lane that ran there has ended. The next
    /// start in that directory reads its files again (`keep_read`), and `last_in` still finds
    /// another checkout of the same repository or the daemon's own generation.
    pub(super) fn forget_read(&self, cwd: &Path) {
        lock(&self.read_settings).remove(cwd);
    }

    /// The settings map and the daemon's own generation, copied out so `last_in` walks the checkouts
    /// on a blocking thread instead of the one that answers clients.
    pub(super) fn last_settings_source(&self) -> (ReadSettings, Arc<Setup>) {
        let daemon = self.held_generation().unwrap_or_else(|| self.cached_held_generation());
        (Arc::clone(&self.read_settings), Arc::clone(&daemon.setup))
    }

    /// `last_in` with the daemon's own generation as it stands. `None` when the daemon never read
    /// the project. It walks the checkouts on the calling thread: a start on the runtime thread takes
    /// `last_settings_source` into its blocking thread instead.
    pub(super) fn last_settings(&self, cwd: &Path) -> Option<Arc<Setup>> {
        let (read, daemon) = self.last_settings_source();
        last_in(&read, Some(&daemon), cwd)
    }

    /// Reads `cwd`'s settings into the kept map before a start, on a blocking thread, so the start's
    /// `check_settings_at_start` finds them there and walks nothing on the runtime thread. A read that
    /// fails is not kept: the start's own check reads the folder again and refuses it.
    pub(super) async fn warm_settings(&self, cwd: &Path) -> Result<Warmed, String> {
        let (read, daemon) = self.last_settings_source();
        let dir = cwd.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let (found, asked) = last_checked(&read, Some(&daemon), &dir);
            let answer = match found {
                Some(setup) => Some(setup),
                None => Setup::read_in(dir.clone(), None).ok().map(|setup| {
                    let setup = Arc::new(setup);
                    keep_read(&read, &dir, Arc::clone(&setup), asked);
                    setup
                }),
            };
            Warmed { dir, answer }
        })
        .await
        .map_err(|error| format!("reading the settings of {}: {error}", cwd.display()))
    }

    /// Refuses a start in `cwd` while a settings file does not load and the daemon never read this
    /// project. It runs before the lane is reserved, so the `task` call says the child did not start
    /// instead of answering that it was spawned and failing afterwards.
    pub(super) fn check_settings_at_start(&self, cwd: &Path, warmed: Option<&Warmed>) -> Result<(), SpawnFailure> {
        // The warm-up already answered for this folder: nothing is walked here.
        if warmed.is_some_and(|warmed| warmed.dir == cwd && warmed.answer.is_some()) {
            return Ok(());
        }
        let (read, daemon) = self.last_settings_source();
        let (found, asked) = last_checked(&read, Some(&daemon), cwd);
        if found.is_some() {
            return Ok(());
        }
        let setup = Setup::read_in(cwd.to_path_buf(), None).map_err(|error| SpawnFailure {
            code: None,
            message: format!("the child did not start: reading the settings of {}: {error:#}", cwd.display()),
            refused: false,
        })?;
        keep_read(&self.read_settings, cwd, Arc::new(setup), asked);
        Ok(())
    }
}
