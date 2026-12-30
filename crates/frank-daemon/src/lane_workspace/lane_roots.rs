//! Which lane ids already have a branch, and which lanes root holds a lane's directory. Moved out
//! of `lane_workspace/mod.rs` unchanged; `lane_workspace` re-exports both public functions, so
//! callers do not change.
//! Source: moved from crates/frank-daemon/src/lane_workspace/mod.rs

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::{common_git_dir, dot_git, is_valid_lane_id};

/// The `lane-N` ids whose branch `frank/lane/lane-N` exists in the repository `dir` is in. It reads
/// the ref store on disk (loose refs, then `packed-refs`) and never runs git, because the daemon
/// calls it on its event loop and a forked git would stall every session. Empty when `dir` is in no
/// repository or the repository has no lane branches. The directory is resolved the way
/// `allocate_request` resolves its source, so a symlink into a repository names the same repository.
pub fn lane_ids_with_branch(dir: &Path) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let Some(common) = dir.ancestors().find_map(common_git_dir) else {
        return ids;
    };
    let branches = [
        crate::lanes::git_peer::lane_branch(""),
        crate::lanes::git_peer::wip_branch(""),
    ];
    for branch in &branches {
        if let Ok(entries) = std::fs::read_dir(common.join("refs/heads").join(branch)) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    ids.extend(entry.file_name().to_str().map(str::to_owned));
                }
            }
        }
    }
    if let Ok(packed) = std::fs::read_to_string(common.join("packed-refs")) {
        for (_, name) in packed.lines().filter_map(|line| line.rsplit_once(' ')) {
            if let Some(heads) = name.strip_prefix("refs/heads/") {
                for branch in &branches {
                    ids.extend(heads.strip_prefix(branch.as_str()).map(str::to_owned));
                }
            }
        }
    }
    ids
}

/// The root that holds lane `lane_id`'s directory: `root`, unless the lane's worktree still sits
/// under a different lanes root. `lanes.workspaceDir` can change while lanes hold worktrees under
/// the old one; git still registers those worktrees at their old paths, and `git worktree add`
/// refuses a branch already checked out there, so a resumed lane must find its old worktree. When
/// `root` holds no worktree for the lane, each source's repository (a row's `cwd`, then its
/// `project`) offers the lanes roots its registry names ([`LANE_ROOTS`]), and the first that holds
/// `<lane_id>/wt/.git` wins; one whose worktree `HEAD` is the lane's branch is preferred. Reads the
/// disk only and never runs git: like [`lane_ids_with_branch`], this runs on the daemon's event
/// loop, where a forked git would stall every session.
pub fn lane_root(root: &Path, sources: &[Option<&Path>], lane_id: &str) -> PathBuf {
    if !is_valid_lane_id(lane_id) || dot_git(&root.join(lane_id).join("wt")).exists() {
        return root.to_path_buf();
    }
    let branch = format!(
        "ref: refs/heads/{}",
        crate::lanes::git_peer::lane_branch(lane_id)
    );
    let mut fallback: Option<PathBuf> = None;
    for source in sources.iter().flatten() {
        let dir = source.canonicalize().unwrap_or_else(|_| source.to_path_buf());
        let Some(common) = dir.ancestors().find_map(common_git_dir) else {
            continue;
        };
        let common = common.canonicalize().unwrap_or(common);
        let mut cache = LANE_ROOTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let roots = cache
            .entry(common)
            .or_insert_with_key(|common| registered_lanes_roots(common));
        for lanes_root in roots.iter() {
            let wt = lanes_root.join(lane_id).join("wt");
            let Ok(text) = std::fs::read_to_string(dot_git(&wt)) else {
                continue;
            };
            let on_branch = text.trim().strip_prefix("gitdir:").is_some_and(|gitdir| {
                std::fs::read_to_string(wt.join(gitdir.trim()).join("HEAD"))
                    .is_ok_and(|head| head.trim() == branch)
            });
            if on_branch {
                return lanes_root.clone();
            }
            fallback.get_or_insert_with(|| lanes_root.clone());
        }
    }
    fallback.unwrap_or_else(|| root.to_path_buf())
}

/// The distinct lanes roots each repository's worktree registry named when it was first scanned,
/// keyed by common git dir, so a listing scans a registry once, not once per lane. Entries never
/// expire: `lanes.workspaceDir` is read once, at daemon start, so any older lanes root already holds
/// its worktrees before the first scan. Read and written by [`lane_root`] only.
static LANE_ROOTS: std::sync::Mutex<BTreeMap<PathBuf, Vec<PathBuf>>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Every `<r>` for which the registry of the common git dir `common` lists a worktree
/// `<r>/<lane id>/wt` whose `.git` exists on disk.
fn registered_lanes_roots(common: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    let Ok(entries) = std::fs::read_dir(common.join("worktrees")) else {
        return roots;
    };
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path().join("gitdir")) else {
            continue;
        };
        // `join` keeps an absolute listed path as it is; a relative one is relative to the entry.
        let gitfile = entry.path().join(text.trim());
        let Some(wt) = gitfile.parent() else {
            continue;
        };
        let Some(lane_dir) = wt.parent() else {
            continue;
        };
        if !gitfile.ends_with("wt/.git")
            || !lane_dir
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_valid_lane_id)
            || !gitfile.exists()
        {
            continue;
        }
        let Some(lanes_root) = lane_dir.parent() else {
            continue;
        };
        let lanes_root = lanes_root
            .canonicalize()
            .unwrap_or_else(|_| lanes_root.to_path_buf());
        if !roots.contains(&lanes_root) {
            roots.push(lanes_root);
        }
    }
    roots
}
