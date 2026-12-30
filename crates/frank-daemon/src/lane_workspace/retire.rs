//! Retiring an ended lane's directory. The lane dir holds the worktree, the lane's own cargo target
//! and its scratch, and the target alone runs to many GB, so deleting it on the daemon's one
//! event-loop thread freezes every chat and lane until the last file is gone. Dropping a
//! [`LaneWorkspace`](super::LaneWorkspace) hands the whole dir to a thread of its own instead.
//!
//! Retiring commits what the lane's own `wt` left uncommitted to `frank/wip/<lane>` (unless it is
//! committed already), saves unsaved work in every repository under it to a verified git bundle under
//! `<agent_dir>/data/lanes-kept`, then renames what goes to a name no lane id can have, prunes the
//! worktree entry the rename orphaned, and deletes the renamed dir. The rename is the only step that
//! changes what a lane id finds, so a lane id never finds a half-deleted dir. Every step runs on the
//! retire thread, never on the daemon's event loop: the save walks the dir and asks git, so a daemon
//! that exits right after a lane settles leaves the whole lane dir, and a later retire or sweep
//! finishes it.
//!
//! A dir with unsaved work that cannot be saved (a git error, an unreadable dir or a bundle that
//! fails `git bundle verify`) is kept and logged with its path and reason; unsaved work is never
//! deleted. A dir a live process names or holds open ([`busy_with`]), and a lane
//! `lanes.keepLaneIds` names, are kept whole. A delete can fail (a writer still filling the dir gives
//! `Directory not empty`), so [`sweep_retired`] deletes the renamed dirs that remain, at daemon start
//! and on each tick of the retire timer. A path one thread is deleting is skipped by every other,
//! and a path's failure is logged once until it is deleted.
//!
//! A workspace dropped is retired by a thread that commits and saves first (unless its leftovers are
//! committed already), so a revive can start in the same dir before that thread renames it. Each such
//! retire holds a claim on its lane dir, taken on the calling thread: a revive calls [`take_back`]
//! before it looks at the folder, and the retire thread renames the dir only while its claim still
//! stands, under the same lock, so a dir a revive took back is kept.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(not(target_os = "linux"))]
use std::time::Instant;

use super::settle::{commit_lane_leftovers, Settle};
use super::unsaved::save_unsaved;
use super::{dot_git, parent_git};
use crate::orch::registry::{Lane, LaneState};
#[cfg(target_os = "linux")]
use frank_proc::process_table::PROC;

/// A lane id never starts with `.`, so no lane dir can have this prefix.
const RETIRING_PREFIX: &str = ".retiring-";

/// Lane dir -> the token of the retire or sweep that holds it. Every retire of a lane dir takes a claim.
static CLAIMS: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());

static NEXT_CLAIM: AtomicU64 = AtomicU64::new(1);

/// The renamed dirs a thread is deleting now.
static DELETING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// The renamed dirs whose failed delete is logged already.
static FAILED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Where bundles of unsaved work are written (`<agent_dir>/data/lanes-kept`), set when lanes load.
static KEPT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Point the bundle saves at `<agent_dir>/data/lanes-kept`.
pub(crate) fn set_kept_dir(dir: PathBuf) {
    *KEPT_DIR.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
}

fn kept_dir() -> Option<PathBuf> {
    KEPT_DIR.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// The lane ids `lanes.keepLaneIds` names. Their folders keep everything: no retire, settle or sweep
/// removes anything in them.
static KEEP_LANE_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Point the retire paths at `lanes.keepLaneIds`, read when the lanes load.
pub(crate) fn set_keep_lane_ids(ids: Vec<String>) {
    *KEEP_LANE_IDS.lock().unwrap_or_else(PoisonError::into_inner) = ids;
}

/// Whether `id` is a lane id `lanes.keepLaneIds` names.
fn keep_lane_id(id: &str) -> bool {
    KEEP_LANE_IDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|kept| kept == id)
}

/// Whether `lane_dir` is a folder `lanes.keepLaneIds` names.
fn keep_lane(lane_dir: &Path) -> bool {
    lane_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(keep_lane_id)
}

/// Retire `lane_dir` whole, whose leftovers `committed` says are already saved to the wip ref. The
/// lane's branch stays in `parent_repo`. `branch` is the lane row's branch for the leftover save, or
/// `None` for the id-derived one. The claim is taken here; the thread does the rest.
pub(super) fn retire(
    parent_repo: PathBuf,
    lane_dir: PathBuf,
    committed: bool,
    branch: Option<String>,
    settle: Settle,
) {
    retire_inner(parent_repo, lane_dir, committed, branch, settle, None);
}

pub(crate) fn retire_with_snapshot(
    parent_repo: PathBuf,
    lane_dir: PathBuf,
    committed: bool,
    branch: Option<String>,
    settle: Settle,
    snapshot: Arc<InUseSnapshot>,
) {
    retire_inner(
        parent_repo,
        lane_dir,
        committed,
        branch,
        settle,
        Some(snapshot),
    );
}

fn retire_inner(
    parent_repo: PathBuf,
    lane_dir: PathBuf,
    committed: bool,
    branch: Option<String>,
    settle: Settle,
    snapshot: Option<Arc<InUseSnapshot>>,
) {
    if keep_lane(&lane_dir) {
        return;
    }
    let Some(token) = claim(&lane_dir) else {
        return;
    };
    let lane_name = lane_dir
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let thread = std::thread::Builder::new()
        .name("frank-lane-retire".to_owned())
        .spawn({
            let lane_dir = lane_dir.clone();
            move || {
                retire_now(
                    &parent_repo,
                    &lane_dir,
                    &lane_name,
                    token,
                    committed,
                    branch.as_deref(),
                    &settle,
                    snapshot.as_deref(),
                );
            }
        });
    if let Err(error) = thread {
        release(&lane_dir, token);
        eprintln!(
            "frank-daemon: lane dir {} kept: no thread to retire it: {error}",
            lane_dir.display()
        );
    }
}

/// Take `lane_dir`'s claim away from the retire that holds it, if one does. A revive calls it before it
/// looks at the folder. Afterwards either the folder has been renamed already (the rename happens under
/// the same lock, so never halfway) or no retire thread will rename it. The only wait is for one rename
/// syscall, so it is safe on the daemon loop.
pub fn take_back(lane_dir: &Path) {
    CLAIMS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(lane_dir);
}

/// Claim `lane_dir` for a new retire thread. `None` when a retire thread already holds it.
fn claim(lane_dir: &Path) -> Option<u64> {
    let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
    if claims.contains_key(lane_dir) {
        return None;
    }
    let token = NEXT_CLAIM.fetch_add(1, Ordering::Relaxed);
    claims.insert(lane_dir.to_path_buf(), token);
    Some(token)
}

/// Drop `lane_dir`'s claim, if it still holds `token`, so a later sweep can retire it.
fn release(lane_dir: &Path, token: u64) {
    let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
    if claims.get(lane_dir) == Some(&token) {
        claims.remove(lane_dir);
    }
}

/// Undo an allocation whose `worktree add` succeeded and whose checkout then failed: the worktree and
/// its registration, the branch that `add -b` made for a lane that is not detached, while it still
/// points at `base`, and the lane dir when this allocation created it. A `git` step that fails is
/// logged.
pub(super) fn discard(parent_repo: &Path, lane_dir: &Path, made_lane_dir: bool, base: &str) {
    let run = |args: &[&std::ffi::OsStr]| match parent_git(parent_repo).args(args).output() {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            eprintln!(
                "frank-daemon: failed allocation not undone: git {args:?}: {}",
                stderr.trim()
            );
            false
        }
        Err(error) => {
            eprintln!("frank-daemon: failed allocation not undone: git {args:?}: {error}");
            false
        }
    };
    let wt = lane_dir.join("wt");
    if !run(&[
        "worktree".as_ref(),
        "remove".as_ref(),
        "--force".as_ref(),
        wt.as_os_str(),
    ]) {
        let _ = std::fs::remove_dir_all(&wt);
        run(&["worktree".as_ref(), "prune".as_ref()]);
    }
    // A lane dir is named for its lane.
    if !super::lane_is_detached(lane_dir)
        && let Some(lane_id) = lane_dir.file_name().and_then(|name| name.to_str())
    {
        let full = format!(
            "refs/heads/{}",
            crate::lanes::git_peer::lane_branch(lane_id)
        );
        run(&[
            "update-ref".as_ref(),
            "-d".as_ref(),
            full.as_ref(),
            base.as_ref(),
        ]);
    }
    if made_lane_dir && let Err(error) = std::fs::remove_dir_all(lane_dir) {
        eprintln!(
            "frank-daemon: failed allocation's lane dir {} kept: {error}",
            lane_dir.display()
        );
    }
}

/// Dirs a tool makes again, at any depth. Used to tell build output from unsaved files.
pub(super) const CACHE_DIRS: [&str; 5] = [
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];

/// The name prefixes of the scratch-root dirs lane `lane-<N>` owns, each followed by `N`: its own id
/// and the verifier forms.
const SCRATCH_PREFIXES: [&str; 5] = ["lane-", "v", "verify-", "verifier-", "kit-"];

/// The scratch dirs lane `lane` can have under `scratch_root` (`gate.scratchRoot`): the
/// [`SCRATCH_PREFIXES`] dirs, when they exist, each with the owning lane id. Empty for a
/// lane id that is not `lane-<N>` or a `scratch_root` that is empty or relative.
fn verify_scratch_dirs(scratch_root: &str, lane: &str) -> Vec<(PathBuf, String)> {
    let root = scratch_root.trim();
    let Some(number) = lane.strip_prefix("lane-").filter(|number| !number.is_empty()) else {
        return Vec::new();
    };
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return Vec::new();
    }
    SCRATCH_PREFIXES
        .iter()
        .map(|prefix| root.join(format!("{prefix}{number}")))
        .filter(|dir| dir.is_dir())
        .map(|dir| (dir, lane.to_owned()))
        .collect()
}

/// Retire each scratch dir in `candidates` (with its owning lane id) whole, with one
/// [`capture_in_use`] scan for the whole batch (a failed scan keeps every dir). Unsaved work is
/// saved to a verified bundle first ([`save_unsaved`]); a save failure keeps the dir.
fn retire_verify_scratch_dirs(
    candidates: Vec<(PathBuf, String)>,
    projects: &BTreeMap<String, PathBuf>,
) {
    let candidates: Vec<(PathBuf, String)> =
        candidates.into_iter().filter(|(_, owner)| !keep_lane_id(owner)).collect();
    if candidates.is_empty() {
        return;
    }
    let dirs: Vec<PathBuf> = candidates.iter().map(|(dir, _)| dir.clone()).collect();
    let Some(snapshot) = capture_in_use(&dirs) else {
        return;
    };
    let kept_dir = kept_dir();
    for (dir, owner) in candidates {
        if busy_with(Some(&snapshot), std::slice::from_ref(&dir))
            .is_none_or(|busy| !busy.is_empty())
        {
            continue;
        }
        let Some(token) = claim(&dir) else {
            continue;
        };
        let project = projects.get(&owner).map(PathBuf::as_path);
        match save_unsaved(&dir, &[], project, &owner, kept_dir.as_deref()) {
            Ok(bundles) => {
                for bundle in bundles {
                    eprintln!(
                        "frank-daemon: lane dir {}: saved unsaved work to {}",
                        dir.display(),
                        bundle.display()
                    );
                }
            }
            Err(reason) => {
                release(&dir, token);
                eprintln!(
                    "frank-daemon: lane dir {} kept: unsaved work could not be saved: {reason}",
                    dir.display()
                );
                continue;
            }
        }
        let aside: Option<PathBuf> = {
            let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
            if claims.get(&dir) != Some(&token) {
                drop(claims);
                continue;
            }
            claims.remove(&dir);
            rename_aside(&dir)
        };
        aside.iter().for_each(|retired| delete(retired));
    }
}

/// Retire the scratch an ended lane left under the shared scratch root `scratch_root`
/// (`gate.scratchRoot`): the [`SCRATCH_PREFIXES`] dirs of lane `lane-<N>`. `lanes.keepLaneIds`, a
/// live process naming a dir or holding a file open under it (one [`capture_in_use`] scan for all the
/// lane's dirs, never per dir; a failed scan keeps them) and the dir's claim ([`claim`]) keep it
/// whole; unsaved work is saved to a verified bundle first ([`save_unsaved`]), and a save failure
/// keeps the dir. What goes is renamed aside and deleted on a thread of its own. An empty or
/// relative `scratch_root` does nothing.
pub fn retire_verify_scratch(scratch_root: &str, lane: &str, project: Option<&Path>) {
    let dirs = verify_scratch_dirs(scratch_root, lane);
    if dirs.is_empty() {
        return;
    }
    let name = lane.to_owned();
    let projects: BTreeMap<String, PathBuf> =
        project.map(|project| (name.clone(), project.to_path_buf())).into_iter().collect();
    let thread = std::thread::Builder::new()
        .name("frank-lane-retire".to_owned())
        .spawn(move || retire_verify_scratch_dirs(dirs, &projects));
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to retire lane {name}'s verifier scratch: {error}");
    }
}

/// Whether the temp-folder name `name` belongs to lane number `number`: `lane-<N>` or `lane<N>`,
/// followed by the end of the name or a character that is not a digit, so `lane-example` never takes
/// `lane-example`.
fn tmp_lane_name_matches(name: &str, number: &str) -> bool {
    ["lane-", "lane"].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix(number))
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// Retire the folders an ended lane `lane-<N>` left directly in the machine temp folder
/// (`std::env::temp_dir()`, the `TMPDIR` the daemon reads): the dirs named for its number
/// ([`tmp_lane_name_matches`]). A link is never followed (the entry type is read without following),
/// and a dir a live process holds, a claimed dir and a dir `lanes.keepLaneIds` names are kept by the
/// same checks as [`retire_verify_scratch`]. A dir that holds a git repository with work no remote holds
/// is kept whole, never bundled and deleted, and so is a dir whose unsaved work cannot be read.
pub fn retire_tmp_lane_dirs(lane: &str, project: Option<&Path>) {
    let Some(number) = lane
        .strip_prefix("lane-")
        .filter(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
    else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let dirs: Vec<(PathBuf, String)> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| tmp_lane_name_matches(&entry.file_name().to_string_lossy(), number))
        .map(|entry| (entry.path(), lane.to_owned()))
        .collect();
    if dirs.is_empty() {
        return;
    }
    let project = project.map(Path::to_path_buf);
    let name = lane.to_owned();
    let thread = std::thread::Builder::new()
        .name("frank-lane-retire".to_owned())
        .spawn(move || {
            let dirs: Vec<(PathBuf, String)> = dirs
                .into_iter()
                .filter(|(dir, _)| {
                    // A bare repository at the root is judged by no check of its children, so it stays.
                    let bare = dir.join("HEAD").is_file()
                        && dir.join("objects").is_dir()
                        && dir.join("refs").is_dir();
                    !bare
                        && matches!(
                            super::unsaved::unsaved_repos(dir, &[], project.as_deref()),
                            Ok(found) if found.is_empty()
                        )
                })
                .collect();
            let projects: BTreeMap<String, PathBuf> =
                project.map(|project| (name, project)).into_iter().collect();
            retire_verify_scratch_dirs(dirs, &projects);
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to retire lane temp dirs: {error}");
    }
}

/// Retry the verifier scratch of the `lanes` (completed, settled, unheld, no successor) in one pass:
/// one [`capture_in_use`] scan covers every dir in the batch, so a dir kept because a live process
/// used it goes on a later pass once that process ends.
pub fn sweep_verify_scratch(
    scratch_root: &str,
    lanes: &[String],
    projects: &BTreeMap<String, PathBuf>,
) {
    let root = scratch_root.trim();
    let root = PathBuf::from(root);
    if !root.is_absolute() || lanes.is_empty() {
        return;
    }
    let wanted: BTreeMap<String, String> = lanes
        .iter()
        .filter_map(|lane| {
            let number = lane.strip_prefix("lane-").filter(|number| !number.is_empty())?;
            Some(SCRATCH_PREFIXES.into_iter().map(move |prefix| {
                (format!("{prefix}{number}"), lane.clone())
            }))
        })
        .flatten()
        .collect();
    if wanted.is_empty() {
        return;
    }
    let dirs: Vec<(PathBuf, String)> = std::fs::read_dir(&root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            wanted.get(&name).map(|owner| (entry.path(), owner.clone()))
        })
        .collect();
    if dirs.is_empty() {
        return;
    }
    let thread = std::thread::Builder::new()
        .name("frank-lane-retire".to_owned())
        .spawn({
            let projects = projects.clone();
            move || retire_verify_scratch_dirs(dirs, &projects)
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to sweep verifier scratch: {error}");
    }
}

/// A file the daemon itself writes into a lane dir: its dot marks, and the lane's `gitconfig`
/// (`lane_gitconfig`). Neither is a user file that keeps the dir.
fn is_daemon_file(name: &str) -> bool {
    name.starts_with('.') || name == "gitconfig"
}

/// Whether `dir` holds only the daemon's own files: no subdirectory, and every file
/// [`is_daemon_file`]. A dir that cannot be read holds something unknown, so it is not.
pub fn holds_only_daemon_files(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().all(|entry| {
        let name = entry.file_name();
        entry.file_type().is_ok_and(|kind| !kind.is_dir())
            && is_daemon_file(&name.to_string_lossy())
    })
}

/// Retire the rowless `lane_dir` whole, for one [`holds_only_daemon_files`] has checked: no
/// worktree and no work to commit, so it is renamed aside and deleted on the retire thread, as any
/// other drop.
pub fn retire_daemon_files_dir(lane_dir: &Path, settle: &Settle) {
    retire(lane_dir.to_path_buf(), lane_dir.to_path_buf(), true, None, settle.clone());
}

const GIB: f64 = 1_073_741_824.0;

/// Remove cargo output from the lane dirs under `root`, the lanes root, on a thread of its own. The
/// output is the cargo targets at the fixed places of a lane dir ([`cargo_outputs`]): a dir that holds a
/// cargo marker ([`cargo_made`]) and that git tracks nothing in. The pass never walks a tree. A `due` dir, whose lanes all settled
/// `lanes.reclaimGraceMinutes` ago, loses all of it. A dir in neither `due` nor `kept`, which no lane row
/// names, loses output idle for `grace`, oldest first, while the output of every lane dir totals over
/// `max_bytes` (0 is no bound). A `kept` dir, and a path a process names or has open ([`in_use`]), stay.
/// A failed process listing, or an `lsof` that fails other than by being missing, ends the pass. A lane `lanes.keepLaneIds` names keeps all of it.
pub fn sweep_lane_targets(
    root: &Path,
    due: Vec<String>,
    mut kept: BTreeSet<String>,
    grace: Duration,
    max_bytes: u64,
) {
    // Claimed on the daemon loop, so a revive's `take_back` calls off the removal. A dir a retire
    // thread holds already is that thread's.
    let due: Vec<(PathBuf, u64)> = due
        .into_iter()
        .filter_map(|id| {
            let lane_dir = root.join(&id);
            let claimed = claim(&lane_dir).map(|token| (lane_dir, token));
            if claimed.is_none() {
                kept.insert(id);
            }
            claimed
        })
        .collect();
    let root = root.to_path_buf();
    let thread = std::thread::Builder::new()
        .name("frank-lane-target-sweep".to_owned())
        .spawn(move || sweep_targets_now(&root, &due, &kept, grace, max_bytes));
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to sweep lane targets: {error}");
    }
}

/// Cargo's own files at the top of a target dir, and `.seed-sha` and `.frank-native-warm`, Frank's
/// build stamps (`tools/build-slot.sh`): a target that holds only a stamp cannot be seeded again,
/// which needs it gone.
const CARGO_FILES: [&str; 9] = [
    ".seed-sha",
    ".frank-native-warm",
    "CACHEDIR.TAG",
    ".rustc_info.json",
    ".cargo-lock",
    ".cargo-build-lock",
    ".cargo-artifact-lock",
    ".package-cache",
    ".future-incompat-report.json",
];

/// Cargo's own dirs at the top of a target dir, besides the profile and target-triple dirs.
const CARGO_DIRS: [&str; 3] = ["doc", "tmp", "package"];

/// The profile dirs cargo writes at the top of a target dir, whether or not a profile's marks are in them.
const PROFILE_NAMES: [&str; 2] = ["debug", "release"];

/// How a target-triple dir's name starts.
const TRIPLE_ARCHES: [&str; 11] = [
    "aarch64", "arm", "i586-", "i686-", "loongarch64-", "powerpc", "riscv", "s390x-", "thumb", "wasm",
    "x86_64",
];

/// Whether git tracks no file in `dir`, or `dir` is in no git repository. `false` when git cannot say.
fn git_tracks_nothing(dir: &Path) -> bool {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return false;
    };
    parent_git(parent)
        .env_remove("GIT_INDEX_FILE")
        .env("LC_ALL", "C")
        .args(["--literal-pathspecs", "ls-files", "--"])
        .arg(name)
        .output()
        .is_ok_and(|output| {
            (output.status.success() && output.stdout.is_empty())
                || output
                    .stderr
                    .starts_with(b"fatal: not a git repository (or any")
        })
}

/// A removal that frees less than this is skipped: it destroys a lane's folder and frees next to
/// nothing.
const WORTH_REMOVING: u64 = 64 * 1024 * 1024;

/// The dirs of a cargo target that `tools/lane-reclaim.py` neither takes nor looks into.
fn is_left_unread(name: &str) -> bool {
    name == ".fingerprint"
        || name == "doc"
        || name.ends_with(".dSYM")
        || name.starts_with("target.partial.")
}

/// Where a sweep candidate lies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    /// `<lane>/wt/target`.
    Worktree,
    /// Directly in the lane dir, or below `<lane>/tmp` or `<lane>/scratch*`.
    Nested,
    /// `<lane>/tmp` or a `<lane>/scratch*` itself, a folder of the lane's own that cargo was pointed
    /// at.
    ScratchRoot,
}

/// The real directories in `dir`; a symlink to one is not among them.
fn real_dirs(dir: &Path) -> impl Iterator<Item = std::fs::DirEntry> + use<> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
}

/// Adds the cargo targets of `lane_dir` outside `wt` at their fixed places, and walks no tree: each real
/// dir directly in it that holds a cargo marker ([`cargo_made`]); and for the real `tmp` and `scratch*`
/// dirs, the dir itself when it holds one, and its `target` when that holds one. A git checkout is never
/// itself a target, and no symlink is followed.
fn scratch_targets(lane_dir: &Path, found: &mut Vec<(PathBuf, Place)>) {
    for entry in real_dirs(lane_dir) {
        let (path, name) = (entry.path(), entry.file_name());
        let name = name.to_string_lossy();
        if name == "tmp" || name.starts_with("scratch") {
            if dot_git(&path).symlink_metadata().is_ok() {
                continue;
            }
            if cargo_made(&path) {
                found.push((path.clone(), Place::ScratchRoot));
            }
            let target = path.join("target");
            if target.symlink_metadata().is_ok_and(|meta| meta.is_dir()) && cargo_made(&target) {
                found.push((target, Place::Nested));
            }
        } else if name != "wt" && dot_git(&path).symlink_metadata().is_err() && cargo_made(&path) {
            found.push((path, Place::Nested));
        }
    }
}

/// Whether `git check-ignore` ignores `wt/target`, run in the worktree `wt`.
fn git_ignores_target(wt: &Path) -> bool {
    parent_git(wt)
        .env_remove("GIT_INDEX_FILE")
        .args(["check-ignore", "-q", "target/"])
        .status()
        .is_ok_and(|status| status.success())
}

/// Whether a git checkout is at or under `path`, or a dir there cannot be listed. Symlinks are not
/// followed.
fn holds_checkout(path: &Path) -> bool {
    if !path.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return true;
    };
    entries
        .flatten()
        .any(|entry| entry.file_name() == ".git" || holds_checkout(&entry.path()))
}

/// The paths the sweep removes from the target at `target`, and how many of its top entries are not
/// cargo's. From `<lane>/wt/target` they are cargo's top entries whole; anywhere else in the lane
/// dir, where a lane keeps files of its own, only [`cargo_parts`].
fn sweepable_entries(target: &Path, place: Place) -> (Vec<PathBuf>, usize) {
    let (entries, kept) = cargo_entries(target);
    if place == Place::Worktree {
        (entries, kept)
    } else {
        (cargo_parts(target, place, &entries), kept)
    }
}

/// The folders of a profile dir that are cargo's.
const PROFILE_FOLDERS: [&str; 4] = ["deps", "examples", "build", "incremental"];

/// The suffixes of what cargo and rustc write in `deps`, `examples` and `build`; `""` is none.
const COMPILED: [&str; 18] = [
    "",
    ".d",
    ".rmeta",
    ".rmeta-link",
    ".rlib",
    ".so",
    ".dylib",
    ".dll",
    ".a",
    ".o",
    ".bc",
    ".dwo",
    ".dwp",
    ".exe",
    ".pdb",
    ".lib",
    ".exp",
    ".wasm",
];

/// The suffixes of a program or library cargo places in a profile dir itself.
const UPLIFTS: [&str; 10] = [
    "", ".rlib", ".so", ".dylib", ".a", ".dll", ".exe", ".wasm", ".rmeta", ".pdb",
];

/// `name` cut before its suffix, as Python's `os.path.splitext` cuts it: leading dots begin none.
fn split_suffix(name: &str) -> (&str, &str) {
    let dots = name.len() - name.trim_start_matches('.').len();
    match name[dots..].rfind('.') {
        Some(at) => name.split_at(dots + at),
        None => (name, ""),
    }
}

/// What goes from a cargo target in the lane dir outside `wt`, the rule of `tools/lane-reclaim.py`
/// `cargo_parts`: in each profile dir the files cargo would name so in its [`PROFILE_FOLDERS`],
/// and each program or library a `<stem>.d` beside it names. A profile dir or folder that is or holds
/// a git checkout, or that git tracks, gives nothing. A symlink stays.
///
/// A child of a `ScratchRoot` that is a target outside its `cargo` entries gives nothing either:
/// [`scratch_targets`] makes it a candidate of its own.
fn cargo_parts(target: &Path, place: Place, cargo: &[PathBuf]) -> Vec<PathBuf> {
    let subdirs = |dir: &Path| {
        real_dirs(dir)
            .filter(|entry| !is_left_unread(&entry.file_name().to_string_lossy()))
            .map(|entry| entry.path())
    };
    let mut profiles = Vec::new();
    for dir in subdirs(target) {
        if is_cargo_profile(&dir) {
            profiles.push(dir);
        } else if place != Place::ScratchRoot
            || cargo.contains(&dir)
            || dot_git(&dir).symlink_metadata().is_ok()
            || !is_cargo_target(&dir)
        {
            profiles.extend(subdirs(&dir).filter(|child| is_cargo_profile(child)));
        }
    }
    let mut take = Vec::new();
    for profile in profiles {
        if dot_git(&profile).symlink_metadata().is_ok() || !git_tracks_nothing(&profile) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&profile) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if kind.is_dir() {
                if PROFILE_FOLDERS.contains(&name) && !holds_checkout(&path) {
                    split_folder(&path, name, 0, &mut take);
                }
            } else if kind.is_file() {
                let (stem, suffix) = split_suffix(name);
                if UPLIFTS.contains(&suffix)
                    && names_artifact(&profile.join(format!("{stem}.d")), stem)
                {
                    take.push(path);
                }
            }
        }
    }
    take
}

/// Adds to `take` what goes from `dir`, a dir in a profile's `folder` (`depth` 0 is the folder
/// itself), and says whether that is all of it, in which case `dir` itself is what is added. Only a
/// file cargo or rustc would name so goes; `build/<pkg>/out`, which a build script fills with
/// anything, goes whole.
fn split_folder(dir: &Path, folder: &str, depth: usize, take: &mut Vec<PathBuf>) -> bool {
    use std::os::unix::fs::{DirEntryExt, MetadataExt};
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut listed = Vec::new();
    let mut whole = true;
    for entry in entries {
        match entry {
            Ok(entry) => listed.push(entry),
            Err(_) => whole = false,
        }
    }
    let hashed = |name: &str| {
        name.len()
            .checked_sub(17)
            .and_then(|at| name.as_bytes().get(at..))
            .is_some_and(|tail| {
                tail[0] == b'-'
                    && tail[1..]
                        .iter()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            })
    };
    let names: BTreeSet<_> = listed.iter().map(|entry| entry.file_name()).collect();
    // cargo hard links examples/<name> to examples/<name>-<hash> and writes no .d for it
    let linked: BTreeSet<u64> = listed
        .iter()
        .filter(|entry| entry.file_name().to_str().is_some_and(hashed))
        .map(|entry| entry.ino())
        .collect();
    let start = take.len();
    for entry in &listed {
        let path = entry.path();
        let name = entry.file_name();
        let (Ok(kind), Some(name)) = (entry.file_type(), name.to_str()) else {
            whole = false;
            continue;
        };
        if kind.is_dir() {
            if is_left_unread(name) {
                whole = false;
            } else if folder == "build" && depth == 1 && name == "out" {
                take.push(path);
            } else {
                whole &= split_folder(&path, folder, depth + 1, take);
            }
            continue;
        }
        let suffix = split_suffix(name).1;
        let known = if folder == "incremental" {
            [".o", ".bc", ".dwo", ".rmeta", ".bin", ".lock"].contains(&suffix)
        } else {
            COMPILED.contains(&suffix) || (folder == "build" && suffix == ".timestamp")
        };
        let cargos = kind.is_file()
            && known
            && (!suffix.is_empty()
                || hashed(name)
                || names.contains(std::ffi::OsStr::new(&format!("{name}.d")))
                || entry
                    .metadata()
                    .is_ok_and(|meta| linked.contains(&meta.ino()))
                || (folder == "build"
                    && (["output", "stderr", "root-output"].contains(&name)
                        || name.starts_with("build-script-")
                        || name.starts_with("build_script_"))));
        if cargos {
            take.push(path);
        } else {
            whole = false;
        }
    }
    if whole {
        take.truncate(start);
        take.push(dir.to_path_buf());
    }
    whole
}

/// Whether `dep_info` is the file cargo writes beside what it built:
/// `<path>/<stem>[.suffix]: <sources>`.
fn names_artifact(dep_info: &Path, stem: &str) -> bool {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    let mut head = Vec::new();
    if !dep_info.is_file()
        || std::fs::File::open(dep_info)
            .and_then(|file| file.take(8192).read_to_end(&mut head))
            .is_err()
    {
        return false;
    }
    let line = head.split(|byte| *byte == b'\n').next().unwrap_or_default();
    let ends_rule = |at: usize| head.get(at + 1).is_none_or(u8::is_ascii_whitespace);
    (0..line.len())
        .find(|&at| line[at] == b':' && ends_rule(at))
        .and_then(|at| Path::new(std::ffi::OsStr::from_bytes(&line[..at])).file_name())
        .and_then(|name| name.to_str())
        .is_some_and(|name| split_suffix(name).0 == stem)
}

/// The allocated bytes a candidate counts against the bound and its newest mtime. A `ScratchRoot`
/// counts only what may go: the lane's other files there are not build output, and targets nested
/// beside them are candidates of their own.
fn candidate_size(target: &Path, place: Place) -> (u64, SystemTime) {
    if place != Place::ScratchRoot {
        return target_bytes(target);
    }
    sweepable_entries(target, place)
        .0
        .iter()
        .fold((0, UNIX_EPOCH), |(bytes, newest), entry| {
            let (size, written) = entry_size(entry);
            (bytes + size, newest.max(written))
        })
}

/// Remove cargo's build output from the idle lane targets under `root`, the lanes root, oldest
/// first, until the targets' total is under `max_bytes`. A target is a real dir with a cargo layout
/// that git tracks no file in: `<lane>/wt/target` when `<lane>/wt` is a real dir and ignores it, and
/// the fixed places [`scratch_targets`] finds; no tree is walked. Only what [`sweepable_entries`] names is removed; anything
/// else stays, and the target with it. A target stays when a process names it or has a file open under it ([`in_use`]), or when a running
/// lane uses its lane dir ([`lanes_in_use`]), judged by `at_start`, the roster this daemon loaded, and by
/// `lanes.tsv` in `store`, read again right before each removal. A transcript, a report or a brief that
/// names a lane dir does not keep its build output.
/// A failed process listing, an `lsof` that fails other than by being missing, or an unreadable `lanes.tsv`, ends the pass. `dry_run` removes nothing and logs each removal it would make, plus one summary line.
/// Each lane dir is claimed ([`claim`]) before anything in it is renamed, and released after; a dir
/// another retire or sweep holds is skipped.
pub fn sweep_lane_targets_bounded(
    root: &Path,
    store: &Path,
    at_start: &[Lane],
    max_bytes: u64,
    dry_run: bool,
) {
    if max_bytes == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        if id.starts_with('.') || keep_lane(&entry.path()) {
            continue;
        }
        let lane_dir = entry.path();
        let wt = lane_dir.join("wt");
        let is_dir = |path: &Path| path.symlink_metadata().is_ok_and(|meta| meta.is_dir());
        let target = wt.join("target");
        let mut targets = Vec::new();
        if is_dir(&wt) && is_dir(&target) && cargo_made(&target) {
            targets.push((target, Place::Worktree));
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            scratch_targets(&lane_dir, &mut targets);
        }
        for (target, place) in targets {
            if !git_tracks_nothing(&target) {
                continue;
            }
            let (bytes, newest) = candidate_size(&target, place);
            candidates.push((id.clone(), target, place, bytes, newest));
        }
    }
    let class_a_dirs = candidates.len();
    let class_a_bytes: u64 = candidates.iter().map(|candidate| candidate.3).sum();
    let mut total = class_a_bytes;
    let bound_gib = max_bytes / 1_073_741_824;
    let mut would_remove_bytes: u64 = 0;
    let mut running_bytes: u64 = 0;
    let mut loaded_lanes = None;
    candidates.sort_by(|a, b| {
        a.4.cmp(&b.4)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    for (id, target, place, bytes, newest) in candidates {
        if total <= max_bytes {
            break;
        }
        let (entries, kept) = sweepable_entries(&target, place);
        let freed: u64 = entries.iter().map(|entry| entry_size(entry).0).sum();
        if freed < WORTH_REMOVING {
            continue;
        }
        let Some(busy) = in_use(std::slice::from_ref(&target)).map(|set| !set.is_empty()) else {
            break;
        };
        let loaded = loaded_lanes.get_or_insert_with(|| lanes_in_use(root, at_start));
        let Some(now) = roster_on_disk(store) else {
            break;
        };
        let mut used = busy
            || loaded.contains(&id)
            || lanes_in_use(root, &now).contains(&id);
        if !used {
            // A lane can be revived after the roster was read. It is read again right before the rename.
            let Some(last) = roster_on_disk(store) else {
                break;
            };
            used = lanes_in_use(root, &last).contains(&id);
        }
        if used {
            running_bytes += bytes;
            continue;
        }
        let age_min = SystemTime::now()
            .duration_since(newest)
            .unwrap_or_default()
            .as_secs()
            / 60;
        let beside = if kept == 0 {
            String::new()
        } else {
            format!("; {kept} entries that are not cargo's stay")
        };
        if dry_run {
            total = total.saturating_sub(freed);
            would_remove_bytes += freed;
            eprintln!(
                "frank-daemon: lane target sweep (dry run): would remove {} ({:.2} GiB, last written {age_min} min ago), lane targets {:.2} GiB of the {bound_gib} GiB bound{beside}",
                target.display(),
                freed as f64 / GIB,
                total as f64 / GIB,
            );
            continue;
        }
        let lane_dir = root.join(&id);
        let Some(token) = claim(&lane_dir) else {
            continue;
        };
        let aside = retired_path(root, &format!("{id}-target"));
        let mut removed_all = true;
        {
            // Under the claims lock, so a revive's `take_back` sees every rename below or none of them.
            let claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
            if claims.get(&lane_dir) != Some(&token) {
                eprintln!(
                    "frank-daemon: lane target {} kept: a revive took its lane dir back",
                    target.display()
                );
                continue;
            }
            if let Err(error) = std::fs::create_dir(&aside) {
                drop(claims);
                release(&lane_dir, token);
                eprintln!(
                    "frank-daemon: lane target {} kept: {} could not be made: {error}",
                    target.display(),
                    aside.display()
                );
                continue;
            }
            // The index is the new name: the parts of two profile dirs share their file names.
            for (index, entry) in entries.iter().enumerate() {
                if let Err(error) = std::fs::rename(entry, aside.join(index.to_string())) {
                    removed_all = false;
                    eprintln!(
                        "frank-daemon: lane target entry {} kept: it could not be renamed into {}: {error}",
                        entry.display(),
                        aside.display()
                    );
                }
            }
            // Only an empty dir can be removed this way, so whatever is not cargo's keeps it. The lane's
            // own `tmp` or `scratch*` stays even when empty: a revived lane finds its folder as before.
            if kept == 0 && removed_all && place != Place::ScratchRoot {
                let _ = std::fs::remove_dir(&target);
            }
        }
        delete(&aside);
        release(&lane_dir, token);
        total = total.saturating_sub(freed);
        eprintln!(
            "frank-daemon: lane target sweep: removed {} ({:.2} GiB, last written {age_min} min ago), lane targets {:.2} GiB of the {bound_gib} GiB bound{beside}",
            target.display(),
            freed as f64 / GIB,
            total as f64 / GIB,
        );
    }
    if total > max_bytes && running_bytes > 0 {
        let dry = if dry_run { " (dry run)" } else { "" };
        eprintln!(
            "frank-daemon: lane target sweep{dry}: stopped with lane targets {:.2} GiB, over the {bound_gib} GiB bound; {:.2} GiB of that belongs to running lanes, which keep it",
            total as f64 / GIB,
            running_bytes as f64 / GIB,
        );
    }
    if dry_run {
        eprintln!(
            "frank-daemon: lane target sweep (dry run): class A idle lane targets {class_a_dirs} dirs {:.2} GiB; bound {bound_gib} GiB; would remove {:.2} GiB",
            class_a_bytes as f64 / GIB,
            would_remove_bytes as f64 / GIB,
        );
    }
}

fn sweep_targets_now(
    root: &Path,
    due: &[(PathBuf, u64)],
    kept: &BTreeSet<String>,
    grace: Duration,
    max_bytes: u64,
) {
    let due_outputs: Vec<(&PathBuf, u64, Vec<PathBuf>)> = due
        .iter()
        .map(|(lane_dir, token)| (lane_dir, *token, cargo_outputs(lane_dir)))
        .collect();
    let mut unnamed = Vec::new();
    let mut counted = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let id = entry.file_name().to_string_lossy().into_owned();
        if id.starts_with('.') || due.iter().any(|(dir, _)| *dir == entry.path()) {
            continue;
        }
        let outputs = cargo_outputs(&entry.path());
        if max_bytes != 0 && !kept.contains(&id) {
            unnamed.extend(outputs);
        } else {
            counted.extend(outputs);
        }
    }
    let all: Vec<PathBuf> = due_outputs
        .iter()
        .flat_map(|(_, _, outputs)| outputs)
        .chain(&unnamed)
        .cloned()
        .collect();
    let busy = in_use(&all);
    let listed = busy.is_some();
    let busy = busy.unwrap_or_default();
    for (lane_dir, token, outputs) in due_outputs {
        for target in outputs
            .iter()
            .filter(|target| listed && !busy.contains(*target))
        {
            let (bytes, _) = entry_size(target);
            let aside = {
                let claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
                if claims.get(lane_dir) != Some(&token) {
                    break;
                }
                rename_target(root, target)
            };
            if let Some(aside) = aside {
                delete(&aside);
                eprintln!(
                    "frank-daemon: lane target sweep: removed {} ({:.2} GiB, its lane settled lanes.reclaimGraceMinutes ago)",
                    target.display(),
                    bytes as f64 / GIB,
                );
            }
        }
        release(lane_dir, token);
    }
    // Sizing walks every target, so it runs only when the bound has something it may remove.
    if !listed || unnamed.is_empty() {
        return;
    }
    let mut total: u64 = counted.iter().map(|target| entry_size(target).0).sum();
    let mut unnamed: Vec<(PathBuf, u64, SystemTime)> = unnamed
        .into_iter()
        .map(|target| {
            let (bytes, newest) = entry_size(&target);
            total += bytes;
            (target, bytes, newest)
        })
        .collect();
    unnamed.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    for (target, bytes, newest) in unnamed {
        if total <= max_bytes {
            break;
        }
        let idle = SystemTime::now().duration_since(newest).unwrap_or_default();
        if idle < grace || busy.contains(&target) {
            continue;
        }
        let Some(aside) = rename_target(root, &target) else {
            continue;
        };
        delete(&aside);
        total -= bytes;
        eprintln!(
            "frank-daemon: lane target sweep: removed {} ({:.2} GiB, last written {} min ago), lane targets {:.2} GiB of the {} GiB bound",
            target.display(),
            bytes as f64 / GIB,
            idle.as_secs() / 60,
            total as f64 / GIB,
            max_bytes / 1_073_741_824,
        );
    }
}

/// The cargo output `lane_dir` holds at its fixed places, with no tree walked. Each candidate is taken as
/// [`target_units`] gives it: the dir whole when cargo's own entries are all it holds, else only those
/// entries, and nothing when it holds `.git` or a git-tracked file. `<lane dir>/target` and
/// `<lane dir>/tmp/target` are checked only when their parent is itself a real dir, and under a real `wt`
/// its `target` (when ignored) and each `target.partial.*` are checked. No symlink is followed on the way
/// to a candidate, and a kept lane has none.
fn cargo_outputs(lane_dir: &Path) -> Vec<PathBuf> {
    let mut outputs = Vec::new();
    let is_dir = |path: &Path| path.symlink_metadata().is_ok_and(|meta| meta.is_dir());
    if !is_dir(lane_dir) || keep_lane(lane_dir) {
        return outputs;
    }
    if is_dir(&lane_dir.join("target")) {
        add_target(&lane_dir.join("target"), &mut outputs);
    }
    let tmp = lane_dir.join("tmp");
    if is_dir(&tmp) {
        let target = tmp.join("target");
        if is_dir(&target) {
            add_target(&target, &mut outputs);
        }
    }
    let wt = lane_dir.join("wt");
    if is_dir(&wt) {
        for entry in real_dirs(&wt) {
            let (path, name) = (entry.path(), entry.file_name());
            let name = name.to_string_lossy();
            let is_target = name == "target";
            if (is_target || name.starts_with("target.partial.")) && (!is_target || git_ignores_target(&wt)) {
                add_target(&path, &mut outputs);
            }
        }
    }
    outputs
}

/// Adds the cargo output of one target dir `path` to `out`: its [`target_units`], if it is a target.
fn add_target(path: &Path, out: &mut Vec<PathBuf>) {
    if let Some((units, _)) = target_units(path) {
        out.extend(units);
    }
}

/// Whether cargo wrote a marker of its own at the top of `dir`: its cache tag, or the rustc info cache
/// a target dir that existed before cargo's first run has instead.
pub(super) fn cargo_made(dir: &Path) -> bool {
    let is_file = |path: &Path| path.symlink_metadata().is_ok_and(|meta| meta.is_file());
    let tag = dir.join("CACHEDIR.TAG");
    is_file(&dir.join(".rustc_info.json"))
        || (is_file(&tag)
            && std::fs::read_to_string(&tag).is_ok_and(|text| text.contains("created by cargo")))
}

/// What goes from `dir` when it is a cargo target ([`cargo_made`]) that git tracks nothing in: `dir`
/// itself when cargo's own entries are all it holds (`true`), else those entries (`false`). `None` when
/// `dir` is not a target or git tracks something in it.
fn target_units(dir: &Path) -> Option<(Vec<PathBuf>, bool)> {
    if !cargo_made(dir) || dot_git(dir).symlink_metadata().is_ok() || !git_tracks_nothing(dir) {
        return None;
    }
    let (cargo, other) = cargo_entries(dir);
    Some(if other == 0 {
        (vec![dir.to_path_buf()], true)
    } else {
        (cargo, false)
    })
}

/// Adds to `out` the cargo output under `dir`, at any depth: each cargo target ([`target_units`]) it
/// holds, and no path inside one. A `.git` dir and a symlink are not followed.
pub(super) fn cargo_output_under(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Some((units, _)) = target_units(dir) {
        out.extend(units);
        return;
    }
    for entry in real_dirs(dir) {
        if entry.file_name() != ".git" {
            cargo_output_under(&entry.path(), out);
        }
    }
}

/// Rename the output dir `target` aside, into `root`. `None` when it is kept.
fn rename_target(root: &Path, target: &Path) -> Option<PathBuf> {
    let label = target.strip_prefix(root).unwrap_or(target).to_string_lossy().replace('/', "-");
    let aside = retired_path(root, &label);
    match std::fs::rename(target, &aside) {
        Ok(()) => Some(aside),
        Err(error) => {
            eprintln!(
                "frank-daemon: lane target {} kept: it could not be renamed to {}: {error}",
                target.display(),
                aside.display()
            );
            None
        }
    }
}

/// What a cargo profile dir holds at least one of.
const PROFILE_MARKS: [&str; 2] = [".fingerprint", ".cargo-lock"];

// The layout test is the one `crates/frank-diagnostics/src/disk_rows.rs` applies for the doctor's
// `lane-targets` row. It is repeated here because this crate sits below `frank-diagnostics`, and a
// landed fix-ledger row names the function there.

/// A cargo target dir: it carries `CACHEDIR.TAG` or `.rustc_info.json`, and holds a profile dir,
/// directly or under a target-triple dir. The tag alone is not enough, other tools write it too.
fn is_cargo_target(dir: &Path) -> bool {
    let marked = ["CACHEDIR.TAG", ".rustc_info.json"]
        .iter()
        .any(|marker| dir.join(marker).symlink_metadata().is_ok_and(|meta| meta.is_file()));
    marked && any_child_dir(dir, |child| is_cargo_profile(child) || holds_cargo_profile(child))
}

/// A cargo profile dir.
fn is_cargo_profile(dir: &Path) -> bool {
    PROFILE_MARKS.iter().any(|mark| dir.join(mark).exists())
}

/// Whether a real child directory of `dir` is a cargo profile dir, as in a target-triple dir.
fn holds_cargo_profile(dir: &Path) -> bool {
    any_child_dir(dir, is_cargo_profile)
}

/// Whether `matches` holds for a real child directory of `dir`; a symlink to one is not looked at.
fn any_child_dir(dir: &Path, matches: impl Fn(&Path) -> bool) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .any(|entry| matches(&entry.path()))
    })
}

/// The entries at the top of `target` that are cargo's own, and how many entries there are that are
/// not. A symlink is never cargo's.
fn cargo_entries(target: &Path) -> (Vec<PathBuf>, usize) {
    let mut cargo = Vec::new();
    let mut other = 0;
    for entry in std::fs::read_dir(target).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let own = entry.file_type().is_ok_and(|kind| {
            if kind.is_file() {
                CARGO_FILES.contains(&name.as_ref())
            } else {
                kind.is_dir()
                    && (CARGO_DIRS.contains(&name.as_ref())
                        || PROFILE_NAMES.contains(&name.as_ref())
                        || is_cargo_profile(&path)
                        || (TRIPLE_ARCHES.iter().any(|arch| name.starts_with(arch))
                            && name.contains('-')
                            && holds_cargo_profile(&path)))
            }
        });
        if own {
            cargo.push(path);
        } else {
            other += 1;
        }
    }
    (cargo, other)
}

/// Allocated bytes and newest mtime of `path`, a regular file or a dir.
fn entry_size(path: &Path) -> (u64, SystemTime) {
    use std::os::unix::fs::MetadataExt;
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => (meta.blocks() * 512, meta.modified().unwrap_or(UNIX_EPOCH)),
        _ => target_bytes(path),
    }
}

/// The last row of each lane in `<store>/lanes.tsv`, the roster as the daemon has written it by now.
/// `None` when the file is there and cannot be read.
pub(super) fn roster_on_disk(store: &Path) -> Option<Vec<Lane>> {
    let path = store.join("lanes.tsv");
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(error) => {
            eprintln!(
                "frank-daemon: lane target sweep stopped: cannot read {}: {error}",
                path.display()
            );
            return None;
        }
    };
    let rows: BTreeMap<String, Lane> = String::from_utf8_lossy(&text)
        .lines()
        .filter_map(Lane::decode)
        .map(|lane| (lane.id.clone(), lane))
        .collect();
    Some(rows.into_values().collect())
}

/// The lane dirs under `root` that a running lane of this machine uses: its own, those of the lanes
/// it was revived from (a revived lane works in its origin's worktree), and the one its cwd is in.
fn lanes_in_use(root: &Path, rows: &[Lane]) -> BTreeSet<String> {
    let by_id: BTreeMap<&str, &Lane> = rows.iter().map(|lane| (lane.id.as_str(), lane)).collect();
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut used = BTreeSet::new();
    for lane in rows
        .iter()
        .filter(|lane| lane.state == LaneState::Running && lane.remote.is_none())
    {
        used.insert(lane.id.clone());
        let mut from = lane.revived_from.as_deref();
        let mut seen = BTreeSet::new();
        while let Some(id) = from.filter(|id| seen.insert(*id)) {
            used.insert(id.to_owned());
            from = by_id.get(id).and_then(|row| row.revived_from.as_deref());
        }
        if let Some(cwd) = lane.cwd.as_deref() {
            let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
            if let Ok(under) = cwd.strip_prefix(&real_root)
                && let Some(first) = under.components().next()
            {
                used.insert(first.as_os_str().to_string_lossy().into_owned());
            }
        }
    }
    used
}

/// Allocated bytes of the regular files under `root`, uncapped, and the newest mtime of any entry
/// under it. Symlinks are not followed. Allocated size (`st_blocks`) is what the disk holds.
fn target_bytes(root: &Path) -> (u64, SystemTime) {
    use std::os::unix::fs::MetadataExt;
    let mut stack = vec![root.to_path_buf()];
    let mut bytes = 0u64;
    let mut newest = UNIX_EPOCH;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if let Ok(modified) = meta.modified() {
                newest = newest.max(modified);
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                bytes += meta.blocks() * 512;
            }
        }
    }
    (bytes, newest)
}

/// Whether `matches` holds for any line of the listing of every process's command line and
/// environment ([`command_lines`]), or `None` when it cannot be read.
pub(crate) fn any_command_line(mut matches: impl FnMut(&str) -> bool) -> Option<bool> {
    let lines = command_lines()?;
    Some(lines.iter().any(|line| matches(line)))
}

/// Every process's command line and environment ([`frank_proc::process_groups::command_lines`]),
/// shared by the callers that arrive while one listing runs, the way [`open_paths`] shares its scan:
/// a caller that arrives during a listing waits for the next one, never a listing that could have
/// started before it registered, so a process it could race is seen. `None` when the listing fails.
fn command_lines() -> Option<Arc<[String]>> {
    #[derive(Default)]
    struct Pending {
        // True when promoted to active; false when the preceding listing failed.
        ready: OnceLock<bool>,
        result: OnceLock<Option<Arc<[String]>>>,
    }
    struct InFlight {
        active: bool,
        pending: Option<Arc<Pending>>,
    }
    static IN_FLIGHT: Mutex<InFlight> = Mutex::new(InFlight {
        active: false,
        pending: None,
    });
    let pending = {
        let mut state = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        if state.active {
            Some(Arc::clone(state.pending.get_or_insert_with(Arc::default)))
        } else {
            state.active = true;
            None
        }
    };
    let run = || -> Option<Arc<[String]>> {
        let result = frank_proc::process_groups::command_lines().map(Arc::from);
        let mut state = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        // Close this batch to new arrivals before any of its callers can start the listing.
        let pending = state.pending.take();
        state.active = pending.is_some() && result.is_some();
        if let Some(pending) = pending {
            let _ = pending.ready.set(state.active);
        }
        result
    };
    if let Some(pending) = pending {
        if !*pending.ready.wait() {
            return None;
        }
        let scan = &pending.result;
        scan.get_or_init(run).clone()
    } else {
        run()
    }
}

/// How long `lsof` has to exit and close its output, and how often its exit is polled.
#[cfg(not(target_os = "linux"))]
const LSOF_WAIT_SECS: u64 = 60;
#[cfg(not(target_os = "linux"))]
const LSOF_POLL_MS: u64 = 50;
#[cfg(not(target_os = "linux"))]
const LSOF_WAIT: Duration = Duration::from_secs(LSOF_WAIT_SECS);

/// Every path a process holds as an open file, working or root directory, program, mapped file or
/// bound unix socket, with other kinds canonicalized. On Linux one `/proc` walk builds the list
/// ([`scan_open_paths_linux`]); elsewhere one `lsof` listing does, and when `lsof` is not installed
/// or not on the daemon's PATH, open files are not checked: an empty listing, so only the command-line check
/// protects paths, logged once. `None` when the listing cannot say: `lsof` cannot start, runs past
/// `LSOF_WAIT`, exits with a status other than 0 or 1, or its listing does not name this process
/// (on Linux, `/proc` cannot be listed or does not name this process). lsof can exit 1 after a good
/// listing, and every process has a cwd to list, so a listing is good only when it names this
/// process's own pid. A caller never shares a scan that could have started before it registered: it
/// joins the next batch instead, or gets `None` if the active scan fails.
fn open_paths() -> Option<Arc<[PathBuf]>> {
    #[derive(Default)]
    struct Pending {
        // True when promoted to active; false when the preceding scan failed.
        ready: OnceLock<bool>,
        result: OnceLock<Option<Arc<[PathBuf]>>>,
    }
    struct InFlight {
        active: bool,
        pending: Option<Arc<Pending>>,
    }
    static IN_FLIGHT: Mutex<InFlight> = Mutex::new(InFlight {
        active: false,
        pending: None,
    });
    let pending = {
        let mut state = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        if state.active {
            Some(Arc::clone(state.pending.get_or_insert_with(Arc::default)))
        } else {
            state.active = true;
            None
        }
    };
    let run = || -> Option<Arc<[PathBuf]>> {
        #[cfg(target_os = "linux")]
        let result = scan_open_paths_linux().map(Arc::from);
        #[cfg(not(target_os = "linux"))]
        let result = scan_open_paths_lsof().map(Arc::from);
        let mut state = IN_FLIGHT.lock().unwrap_or_else(PoisonError::into_inner);
        // Close this batch to new arrivals before any of its callers can start the scan.
        let pending = state.pending.take();
        state.active = pending.is_some() && result.is_some();
        if let Some(pending) = pending {
            let _ = pending.ready.set(state.active);
        }
        result
    };
    if let Some(pending) = pending {
        // Never wait or scan under the registry lock. Only this batch shares its result.
        if !*pending.ready.wait() {
            return None;
        }
        let scan = &pending.result;
        scan.get_or_init(run).clone()
    } else {
        run()
    }
}

/// Every path a process on this machine holds open or mapped, read from `/proc`: its working and
/// root directories and its executed program, its open descriptors (regular files, directories and
/// bound unix sockets named in `/proc/net/unix`), and the files its `maps` name (program, libraries
/// and other mapped files). Paths the kernel reports for a deleted file keep the ` (deleted)`
/// suffix the kernel prints, which still lies under the folder that held the file. `None` when
/// `/proc` cannot be listed, does not name this process, or one of its entries cannot be read for a
/// reason other than another process's permissions or exit (which lsof cannot read either), so a
/// short listing never reads as idle. The paths come back sorted.
#[cfg(target_os = "linux")]
fn scan_open_paths_linux() -> Option<Vec<PathBuf>> {
    use std::io::ErrorKind;

    // A process entry that has gone (its fd closed between the listing and the read, or the process exited)
    // holds nothing, so NotFound is always skipped, the daemon's own fds included: the daemon opens and
    // closes fds while the scan runs. Another user's process this user may not inspect is skipped too, as
    // lsof skips it; any other error leaves the listing incomplete.
    fn skippable(error: &std::io::Error, other: bool) -> bool {
        error.kind() == ErrorKind::NotFound || (other && error.kind() == ErrorKind::PermissionDenied)
    }

    let dir = std::fs::read_dir(PROC).ok()?;
    let me = std::process::id();
    let sockets = unix_socket_paths()?;
    let mut paths = BTreeSet::new();
    let mut saw_self = false;
    for entry in dir {
        let entry = entry.ok()?;
        let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let (is_self, may_skip) = (pid == me, pid != me);
        saw_self |= is_self;
        let base = format!("{PROC}/{pid}");
        for leaf in ["cwd", "root", "exe"] {
            match std::fs::read_link(format!("{base}/{leaf}")) {
                Ok(target) => {
                    paths.insert(target);
                }
                Err(error) if skippable(&error, may_skip) => {}
                Err(_) => return None,
            }
        }
        match std::fs::read_dir(format!("{base}/fd")) {
            Ok(fds) => {
                for fd in fds {
                    let fd = match fd {
                        Ok(fd) => fd,
                        Err(error) if skippable(&error, may_skip) => break,
                        Err(_) => return None,
                    };
                    let target = match std::fs::read_link(fd.path()) {
                        Ok(target) => target,
                        Err(error) if skippable(&error, may_skip) => continue,
                        Err(_) => return None,
                    };
                    let bytes = target.as_os_str().as_encoded_bytes().to_vec();
                    if bytes.first() == Some(&b'/') {
                        paths.insert(target);
                    } else if let Some(inode) = socket_inode(&bytes)
                        && let Some(path) = sockets.get(&inode)
                    {
                        paths.insert(path.clone());
                    }
                }
            }
            Err(error) if skippable(&error, may_skip) => {}
            Err(_) => return None,
        }
        match std::fs::read(format!("{base}/maps")) {
            Ok(maps) => {
                for line in maps.split(|byte| *byte == b'\n') {
                    if let Some(path) = maps_path(line) {
                        paths.insert(path);
                    }
                }
            }
            Err(error) if skippable(&error, may_skip) => {}
            Err(_) => return None,
        }
    }
    if !saw_self {
        return None;
    }
    let mut out: Vec<PathBuf> = paths.into_iter().collect();
    out.sort_unstable();
    Some(out)
}

/// The bind path of every bound unix socket in `/proc/net/unix`, by its inode. `None` when the
/// table cannot be read (`Some` empty on a kernel without unix sockets).
#[cfg(target_os = "linux")]
fn unix_socket_paths() -> Option<std::collections::HashMap<u64, PathBuf>> {
    use std::os::unix::ffi::OsStringExt;

    let mut sockets = std::collections::HashMap::new();
    let text = match std::fs::read(format!("{PROC}/net/unix")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(sockets),
        Err(_) => return None,
    };
    // One field of a row: its bytes and the rest of the row after it.
    fn next_field(row: &[u8]) -> Option<(&[u8], &[u8])> {
        let row = row.trim_ascii_start();
        let end = row.iter().position(|byte| *byte == b' ').unwrap_or(row.len());
        (end > 0).then(|| (&row[..end], &row[end..]))
    }
    for line in text.split(|byte| *byte == b'\n').skip(1) {
        // Num RefCount Protocol Flags Type St Inode Path: the inode is the seventh field, and the
        // path is the rest of the row (a path may hold spaces; the kernel prints it last).
        let mut rest: &[u8] = line;
        let mut inode = None;
        for _ in 0..7 {
            let Some((field, after)) = next_field(rest) else {
                break;
            };
            inode = Some(field);
            rest = after;
        }
        let (Some(inode), path) = (inode, rest.trim_ascii_start()) else {
            continue;
        };
        if path.first() != Some(&b'/') {
            continue;
        }
        let Some(inode) = std::str::from_utf8(inode).ok().and_then(|text| text.parse::<u64>().ok()) else {
            continue;
        };
        let path = PathBuf::from(std::ffi::OsString::from_vec(path.to_vec()));
        sockets.insert(inode, path.canonicalize().unwrap_or(path));
    }
    Some(sockets)
}

/// The inode of a `socket:[<inode>]` descriptor link, when the link names a socket.
#[cfg(target_os = "linux")]
fn socket_inode(link: &[u8]) -> Option<u64> {
    let rest = link.strip_prefix(b"socket:[")?.strip_suffix(b"]")?;
    std::str::from_utf8(rest).ok()?.parse::<u64>().ok()
}

/// The pathname of one `/proc/<pid>/maps` line: the sixth field, when it names a file.
#[cfg(target_os = "linux")]
fn maps_path(line: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    let mut rest = line;
    for _ in 0..5 {
        let start = rest.iter().position(|byte| !byte.is_ascii_whitespace())?;
        rest = &rest[start..];
        let end = rest.iter().position(|byte| byte.is_ascii_whitespace()).unwrap_or(rest.len());
        rest = &rest[end..];
    }
    let start = rest.iter().position(|byte| !byte.is_ascii_whitespace())?;
    let path = &rest[start..];
    if path.first() != Some(&b'/') {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsString::from_vec(path.to_vec())))
}

#[cfg(not(target_os = "linux"))]
fn scan_open_paths_lsof() -> Option<Vec<PathBuf>> {
    use std::io::ErrorKind;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    use frank_proc::process_groups::{
        LeaderReap, Pgid, kill_group, reap_leader, register_pending_leader,
    };

    let mut child = match std::process::Command::new("lsof")
        .args(["-w", "-n", "-P", "-F", "ptn"])
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            static MISSING: std::sync::Once = std::sync::Once::new();
            MISSING.call_once(|| {
                eprintln!("frank-daemon: lsof not found: open files are not checked, only ps names")
            });
            return Some(Vec::new());
        }
        Err(error) => {
            eprintln!("frank-daemon: lsof failed: {error}");
            return None;
        }
    };
    let deadline = Instant::now() + LSOF_WAIT;
    let Some(group) = Pgid::new(child.id()) else {
        let _ = child.kill();
        let _ = child.wait();
        eprintln!("frank-daemon: lsof failed: no process group id");
        return None;
    };
    let text = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("stdout is not piped"))
        .and_then(|stdout| read_lsof(stdout, group.get(), deadline));
    // WNOWAIT leaves the leader's pid reserved even if it exited before its helpers.
    // Stop any helpers still in the group before reaping. If we lost ownership (ECHILD),
    // do not signal a group that might be unrelated.
    if !text.as_ref().is_err_and(|error| error.raw_os_error() == Some(libc::ECHILD)) {
        kill_group(group);
        if text.is_err() {
            let _ = child.kill();
        }
        if reap_leader(group, crate::group_reaper::REAP_GRACE) == LeaderReap::StillRunning {
            register_pending_leader(group);
        }
    }
    let text = match text {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::TimedOut => {
            eprintln!(
                "frank-daemon: lsof ran past {}s: open files unknown",
                LSOF_WAIT.as_secs()
            );
            return None;
        }
        Err(error) => {
            eprintln!("frank-daemon: lsof failed: {error}");
            return None;
        }
    };
    let own = format!("p{}", std::process::id());
    if !text.split(|byte| *byte == b'\n').any(|line| line == own.as_bytes()) {
        eprintln!("frank-daemon: lsof listed no line {own}: open files unknown");
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut parents = BTreeMap::new();
    // lsof prints a file's `t` (type) line before its `n` (name) line. `p` and `f` start a new file, so
    // a type never carries over to a name that has none of its own.
    let mut kind: &[u8] = b"";
    Some(
        text.split(|byte| *byte == b'\n')
            .filter_map(|line| {
                match line.first() {
                    Some(b't') => kind = &line[1..],
                    Some(b'p' | b'f') => kind = b"",
                    _ => {}
                }
                let path = line.strip_prefix(b"n")?;
                Some((kind, path))
            })
            .filter(|(_, path)| path.starts_with(b"/"))
            .filter(|(_, path)| seen.insert(*path))
            .map(|(kind, raw)| {
                let path = PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec()));
                // lsof names a regular file or directory by its resolved path, which holds no symlink.
                // Other types, such as a unix socket's bind path, are resolved below.
                if matches!(kind, b"REG" | b"DIR") {
                    return path;
                }
                // A trailing slash or /. makes lstat follow the last named component.
                if !raw.ends_with(b"/")
                    && !raw.ends_with(b"/.")
                    && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                    && path.symlink_metadata().is_ok_and(|meta| !meta.is_symlink())
                    && let Some(real) = parents
                        .entry(parent.to_owned())
                        .or_insert_with(|| parent.canonicalize().ok())
                {
                    return real.join(name);
                }
                path.canonicalize().unwrap_or(path)
            })
            .collect(),
    )
}

/// Drain the pipe and observe the leader's exit within one deadline, without reaping it.
#[cfg(not(target_os = "linux"))]
fn read_lsof(
    mut stdout: std::process::ChildStdout,
    pid: libc::pid_t,
    deadline: Instant,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};
    use std::os::fd::AsRawFd;

    let fd = stdout.as_raw_fd();
    // SAFETY: fcntl reads and sets the status flags of the open pipe descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(Error::last_os_error());
    }
    let mut text = Vec::new();
    let mut buf = [0; 8192];
    let mut eof = false;
    let mut exited = false;
    loop {
        if Instant::now() >= deadline {
            return Err(ErrorKind::TimedOut.into());
        }
        if !eof {
            match stdout.read(&mut buf) {
                Ok(0) => eof = true,
                Ok(n) => {
                    text.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        if !exited {
            exited = lsof_exited(pid)?;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        if eof {
            if exited {
                return Ok(text);
            }
            std::thread::sleep(remaining.min(Duration::from_millis(LSOF_POLL_MS)));
        } else {
            let mut pipe = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout = remaining.as_millis().clamp(1, LSOF_POLL_MS.into()) as libc::c_int;
            // SAFETY: poll takes one live pollfd and waits only for the given interval.
            if unsafe { libc::poll(&mut pipe, 1, timeout) } < 0 {
                let error = Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// Whether lsof exited with a usable status. Leave its status and pid for cleanup to reap.
#[cfg(not(target_os = "linux"))]
fn lsof_exited(pid: libc::pid_t) -> std::io::Result<bool> {
    use std::io::{Error, ErrorKind};

    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: waitid writes into info and does not reap the named child with WNOWAIT.
    let answer = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if answer != 0 {
        let error = Error::last_os_error();
        return if error.kind() == ErrorKind::Interrupted {
            Ok(false)
        } else {
            Err(error)
        };
    }
    // SAFETY: info was zeroed (including si_pid for no exit) and waitid succeeded.
    let info = unsafe { info.assume_init() };
    if unsafe { info.si_pid() } != pid {
        return Ok(false);
    }
    // SAFETY: waitid filled the child's exit information.
    let status = unsafe { info.si_status() };
    match (info.si_code, status) {
        (libc::CLD_EXITED, 0 | 1) => Ok(true),
        (libc::CLD_EXITED, code) => Err(Error::other(format!("exit status: {code}"))),
        (_, signal) => Err(Error::other(format!("signal: {signal}"))),
    }
}

/// A per-sweep snapshot of the command lines naming the sweep's lane dirs and the full `lsof` open-path
/// listing, so retiring each due lane checks busyness without listing processes or running `lsof` again.
pub(crate) struct InUseSnapshot {
    command_lines: Vec<String>,
    open: Arc<[PathBuf]>,
}

pub(crate) fn capture_in_use(lane_dirs: &[PathBuf]) -> Option<Arc<InUseSnapshot>> {
    if lane_dirs.is_empty() {
        return Some(Arc::new(InUseSnapshot {
            command_lines: Vec::new(),
            open: Arc::default(),
        }));
    }
    let needles: Vec<String> = lane_dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let mut found = Vec::new();
    for line in command_lines()?.iter() {
        if needles.iter().any(|n| line.contains(n.as_str())) {
            found.push(line.clone());
        }
    }
    let open = open_paths()?;
    Some(Arc::new(InUseSnapshot { command_lines: found, open }))
}

impl InUseSnapshot {
    pub(crate) fn busy(&self, paths: &[PathBuf]) -> BTreeSet<PathBuf> {
        let mut busy = BTreeSet::new();
        for line in &self.command_lines {
            for path in paths {
                if line.contains(&*path.to_string_lossy()) {
                    busy.insert(path.clone());
                }
            }
        }
        for path in paths {
            let real = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            if self.open.iter().any(|file| file.starts_with(&real)) {
                busy.insert(path.clone());
            }
        }
        busy
    }
}

fn busy_with(
    snapshot: Option<&InUseSnapshot>,
    paths: &[PathBuf],
) -> Option<BTreeSet<PathBuf>> {
    match snapshot {
        None => in_use(paths),
        Some(snapshot) => Some(snapshot.busy(paths)),
    }
}

/// The paths in `paths` that a live process names on its command line ([`busy_paths`]) or has a file
/// open under, per `lsof` ([`open_paths`]; with no `lsof` installed only command lines count). `None` when the process listing or
/// `lsof` cannot say otherwise.
fn in_use(paths: &[PathBuf]) -> Option<BTreeSet<PathBuf>> {
    if paths.is_empty() {
        return Some(BTreeSet::new());
    }
    let mut busy = busy_paths(paths)?;
    let open = open_paths()?;
    busy.extend(
        paths
            .iter()
            .filter(|path| {
                let real = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
                open.iter().any(|file| file.starts_with(&real))
            })
            .cloned(),
    );
    Some(busy)
}

/// The paths in `paths` that a live process's command line names ([`command_lines`]), so cargo output
/// or a worktree a process runs in is kept. `None` when the listing fails; no listing for no paths.
fn busy_paths(paths: &[PathBuf]) -> Option<BTreeSet<PathBuf>> {
    if paths.is_empty() {
        return Some(BTreeSet::new());
    }
    let mut busy = BTreeSet::new();
    for line in command_lines()?.iter() {
        for path in paths {
            if line.contains(&*path.to_string_lossy()) {
                busy.insert(path.clone());
            }
        }
    }
    Some(busy)
}

/// Delete, on a thread of its own, every renamed dir in `root`, the lanes root, that no thread is
/// deleting: one an earlier daemon did not finish, or one whose delete failed.
pub fn sweep_retired(root: &Path) {
    let root = root.to_path_buf();
    let thread = std::thread::Builder::new()
        .name("frank-lane-sweep".to_owned())
        .spawn(move || {
            let Ok(entries) = std::fs::read_dir(&root) else {
                return;
            };
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(RETIRING_PREFIX))
                {
                    delete(&entry.path());
                }
            }
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to delete retired lane dirs: {error}");
    }
}

/// The retire thread's work for `lane_dir`, which `token` claims: commit its leftovers unless they are
/// committed, save any other unsaved work to a verified bundle, keep the dir when a live process names
/// it or the save fails, and otherwise rename the whole dir aside under the claim, prune the worktree
/// entry the rename orphaned and delete the renamed dir.
fn retire_now(
    parent_repo: &Path,
    lane_dir: &Path,
    lane_name: &str,
    token: u64,
    committed: bool,
    branch: Option<&str>,
    settle: &Settle,
    snapshot: Option<&InUseSnapshot>,
) {
    // A dir the tick's snapshot already names as held is kept whole, so it is not committed or saved
    // again every tick. Nothing is renamed or deleted here, so no unsaved work is lost; the check after
    // the save still runs for a holder that appears during it.
    if snapshot.is_some() && busy_with(snapshot, &[lane_dir.to_path_buf()]).is_none_or(|set| !set.is_empty()) {
        release(lane_dir, token);
        return;
    }
    if !committed {
        if let Err(error) = commit_lane_leftovers(lane_dir, branch, settle) {
            release(lane_dir, token);
            eprintln!(
                "frank-daemon: lane dir {} kept: its uncommitted work could not be committed: {error}",
                lane_dir.display()
            );
            return;
        }
    }
    let project = (!parent_repo.as_os_str().is_empty()).then_some(parent_repo);
    // Checked before the claims lock and the rename, since saving walks the dir and runs git. A
    // failure keeps the dir whole, and the next retire tick tries again.
    match save_unsaved(lane_dir, &settle.exclude, project, lane_name, kept_dir().as_deref()) {
        Ok(bundles) => {
            for bundle in bundles {
                eprintln!(
                    "frank-daemon: lane dir {}: saved unsaved work to {}",
                    lane_dir.display(),
                    bundle.display()
                );
            }
        }
        Err(reason) => {
            release(lane_dir, token);
            eprintln!(
                "frank-daemon: lane dir {} kept: unsaved work could not be saved: {reason}",
                lane_dir.display()
            );
            return;
        }
    }
    // A lane dir a live process names or has a file open in stays whole, and so does every dir when
    // the process listing or `lsof` fails ([`busy_with`]).
    if busy_with(snapshot, &[lane_dir.to_path_buf()]).is_none_or(|set| !set.is_empty()) {
        release(lane_dir, token);
        return;
    }
    let aside = {
        // Renamed under the lock, so a revive's `take_back` sees the rename or the claim, never half.
        let mut claims = CLAIMS.lock().unwrap_or_else(PoisonError::into_inner);
        if claims.get(lane_dir) != Some(&token) {
            drop(claims);
            eprintln!(
                "frank-daemon: lane dir {} kept: a revive took it back",
                lane_dir.display()
            );
            return;
        }
        claims.remove(lane_dir);
        rename_aside(lane_dir)
    };
    if !parent_repo.as_os_str().is_empty() {
        let _ = parent_git(parent_repo).args(["worktree", "prune"]).status();
    }
    if let Some(aside) = aside {
        delete(&aside);
    }
}

/// `<root>/.retiring-<label>-<nanoseconds>`. The time keeps a second retiring of one label from
/// meeting a renamed dir an earlier daemon left behind.
fn retired_path(root: &Path, label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    root.join(format!("{RETIRING_PREFIX}{label}-{nanos}"))
}

/// Rename `lane_dir` to `<root>/.retiring-<lane id>-<nanoseconds>` and return that path.
/// `None` when the dir is gone already, or when the rename failed and the dir is kept.
fn rename_aside(lane_dir: &Path) -> Option<PathBuf> {
    let id = lane_dir
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let retired = retired_path(lane_dir.parent().unwrap_or_else(|| Path::new(".")), &id);
    match std::fs::rename(lane_dir, &retired) {
        Ok(()) => Some(retired),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!(
                "frank-daemon: lane dir {} kept: it could not be renamed to {}: {error}",
                lane_dir.display(),
                retired.display()
            );
            None
        }
    }
}

/// Delete the renamed dir `dir`, unless another thread is deleting it.
fn delete(dir: &Path) {
    if !DELETING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(dir.to_path_buf())
    {
        return;
    }
    // A large file is renamed aside on its own.
    let removed = match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => std::fs::remove_file(dir),
        removed => removed,
    };
    // A directory without owner rwx (EACCES) or a macOS user-immutable entry (EPERM) refuses.
    let removed = match removed {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            remove_unlocking(dir, dir)
        }
        removed => removed,
    };
    let mut failed = FAILED.lock().unwrap_or_else(PoisonError::into_inner);
    match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            if failed.insert(dir.to_path_buf()) {
                eprintln!(
                    "frank-daemon: retired lane dir {} not deleted, later sweeps retry it without logging again: {error}",
                    dir.display()
                );
            }
        }
        _ => {
            failed.remove(dir);
        }
    }
    drop(failed);
    DELETING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(dir);
}

/// Remove `path`, which is `root` or lies under it, depth first and without following symlinks,
/// giving a real directory owner rwx before listing it, and clearing the macOS user-immutable flag
/// where it refuses a chmod or a removal. Nothing outside `root` is changed. An error names its path.
fn remove_unlocking(root: &Path, path: &Path) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::os::unix::fs::PermissionsExt;
    let at = |path: &Path, error: Error| {
        Error::new(error.kind(), format!("{}: {error}", path.display()))
    };
    // An entry another delete took first is already what this one wants.
    let gone_is_done = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result.map_err(|error| at(path, error)),
    };
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) => return gone_is_done(Err(error)),
    };
    if meta.is_dir() {
        let mut permissions = meta.permissions();
        let mode = permissions.mode();
        if mode & 0o700 != 0o700 {
            permissions.set_mode(mode | 0o700);
            // An immutable directory refuses chmod.
            let opened =
                clear_immutable(path).and_then(|_| std::fs::set_permissions(path, permissions));
            if let Err(error) = opened {
                return gone_is_done(Err(error));
            }
        }
        let entries = match std::fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) => return gone_is_done(Err(error)),
        };
        for entry in entries {
            remove_unlocking(root, &entry.map_err(|error| at(path, error))?.path())?;
        }
    }
    let remove = || {
        if meta.is_dir() {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        }
    };
    let mut removed = remove();
    if removed
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(libc::EPERM))
    {
        let mut cleared = clear_immutable(path).map_err(|error| at(path, error))?;
        // An immutable parent refuses the unlink too. `root`'s parent is not this delete's to change.
        if path != root
            && let Some(parent) = path.parent()
        {
            cleared |= clear_immutable(parent).map_err(|error| at(path, error))?;
        }
        if cleared {
            removed = remove();
        }
    }
    gone_is_done(removed)
}

/// Clear `UF_IMMUTABLE`, and no other flag, on `path` itself, not on what a symlink names. `true`
/// when the flag was set and is now cleared.
#[cfg(target_os = "macos")]
fn clear_immutable(path: &Path) -> std::io::Result<bool> {
    use std::os::macos::fs::MetadataExt;
    use std::os::unix::ffi::OsStrExt;
    let flags = std::fs::symlink_metadata(path)?.st_flags();
    if flags & libc::UF_IMMUTABLE == 0 {
        return Ok(false);
    }
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `name` is a NUL-terminated string that lives across the call.
    if unsafe { libc::lchflags(name.as_ptr(), flags & !libc::UF_IMMUTABLE) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(true)
}

/// Only macOS has the user-immutable flag cleared here, so there is never one to clear.
#[cfg(not(target_os = "macos"))]
fn clear_immutable(_path: &Path) -> std::io::Result<bool> {
    Ok(false)
}
