use super::*;
use crate::lane_workspace::{DETACHED, DETACHED_HEAD, lane_is_detached};

/// The lane whose workspace directory `row` works in. A revived write row reuses its origin's
/// directory (`root/<origin>/wt`, on the origin's branch), so its owner is the root of its
/// `revived_from` chain. Any other row owns its own: a revived reader's tree is cut under its own id. Every workspace lookup in this file goes through this.
pub(crate) fn workspace_owner(orch: &Orch, row: &Lane) -> String {
    let mut owner = row.id.clone();
    let mut from = row.revived_from.clone().filter(|_| row.write);
    while let Some(origin) = from {
        from = orch
            .lane_or_archived(&origin)
            .and_then(|origin_row| origin_row.revived_from.clone());
        owner = origin;
    }
    owner
}

/// Directories a revived write row still works in, keyed by the original lane's id.
pub(crate) fn revived_kept_dirs(orch: &Orch) -> HashSet<String> {
    let mut kept = HashSet::new();
    for row in orch.known_rows() {
        let row: &Lane = &row;
        if row.write && !row.shares_checkout && orch.goes_on(row) {
            let owner = workspace_owner(orch, row);
            if owner != row.id {
                kept.insert(owner);
            }
        }
    }
    kept
}

/// Whether a read-only lane had a tree of its own, and the commit that tree was cut at: its row's
/// start head, else the detached marker in `lane_dir`. `Some(None)` is a tree with no recorded commit;
/// `None` is a lane that ran in the checkout.
pub(crate) fn reader_tree_head(
    start_head: Option<&str>,
    lane_dir: &Path,
) -> Option<Option<String>> {
    if let Some(head) = start_head {
        return Some(Some(head.to_owned()));
    }
    lane_is_detached(lane_dir).then(|| {
        std::fs::read_to_string(lane_dir.join(DETACHED_HEAD))
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|head| !head.is_empty())
    })
}

/// Checks out lane `owner`'s gone worktree again: from its branch for a write lane (`reader` is
/// `None`), else detached at exactly the commit the reader's tree was cut at. `Err` is the reason the
/// lane cannot resume. Runs git, so a caller on the daemon loop spawns it on the blocking pool.
pub(super) fn check_out(
    root: &Path,
    owner: &str,
    cwd: &Path,
    reader: Option<Option<String>>,
) -> Result<(), String> {
    let Some(head) = reader else {
        return LaneWorkspace::rebuild(root, owner, cwd).map_err(|error| {
            format!(
                "its worktree is gone and could not be checked out again from its branch: {error}"
            )
        });
    };
    check_out_reader(root, owner, cwd, head.as_deref()).map_err(|error| {
        format!(
            "its worktree is gone and could not be checked out again at its start commit: {error}"
        )
    })
}

/// `rebuild` falls back to the checkout's `HEAD` for a commit it cannot find, so the commit is looked
/// up first, and the marker is written again for a lane dir that is gone with its worktree.
fn check_out_reader(
    root: &Path,
    owner: &str,
    cwd: &Path,
    head: Option<&str>,
) -> Result<(), String> {
    let head = head.ok_or_else(|| "it recorded no start commit".to_owned())?;
    let commit = frank_archive::session_archive::full_sha_in(cwd, head)
        .ok_or_else(|| format!("base commit {head} is unavailable in {}", cwd.display()))?;
    let lane_dir = root.join(owner);
    std::fs::create_dir_all(&lane_dir)
        .and_then(|()| std::fs::write(lane_dir.join(DETACHED), ""))
        .and_then(|()| std::fs::write(lane_dir.join(DETACHED_HEAD), format!("{commit}\n")))
        .map_err(|error| error.to_string())?;
    LaneWorkspace::rebuild(root, owner, cwd).map_err(|error| error.to_string())
}
