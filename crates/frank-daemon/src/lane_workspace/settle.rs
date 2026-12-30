//! A settled write lane's leftover work, saved as one commit on `frank/wip/<lane>`, never on the
//! lane's own branch: the branch moves only by the lane's own commits and by the gate, so no settle
//! can put an unreviewed commit on it, gated or not. The commit leaves out `target.partial.*` build
//! output and the `lanes.settleExclude` globs (a reviewer model's scratch directory, for one). A
//! revive cherry-picks the wip commit into its fresh worktree as uncommitted changes
//! ([`super::reapply_wip`]).

use std::path::Path;

use frank_settings::lanes::LanesSettings;

use super::{git_answer, git_bytes, git_out, is_ancestor, named_commit};

/// What a settled lane's leftover commit carries: its trailer and the `lanes.settleExclude` globs.
#[derive(Clone, Debug, Default)]
pub struct Settle {
    pub trailer: String,
    pub exclude: Vec<String>,
}

impl Settle {
    /// The settle settings of `settings`, read where a write lane is set up or settles.
    pub fn of(settings: &LanesSettings) -> Self {
        Self {
            trailer: settings.commit_trailer.clone(),
            exclude: settings.settle_exclude.clone(),
        }
    }
}

/// [`LaneWorkspace::commit_leftovers`] for the lane dir `lane_dir`, which the retiring thread has
/// once the workspace is gone.
pub(super) fn commit_lane_leftovers(
    lane_dir: &Path,
    branch: Option<&str>,
    settle: &Settle,
) -> Result<(Option<String>, bool), String> {
    let lane = lane_dir
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    save_dirt(
        &lane_dir.join("wt"),
        &lane,
        branch,
        &format!("WIP: uncommitted work left when lane {lane} settled"),
        &settle.trailer,
        &settle.exclude,
    )
}

/// Whether git ignores `rel`, a path under `dir`, so the add must not name it as a pathspec.
/// `check-ignore` exits 0 for yes and 1 for no; any other exit is an error.
fn git_ignores(dir: &Path, rel: &Path) -> Result<bool, String> {
    git_answer(dir, &["check-ignore", "-q", "--", &format!("./{}", rel.display())]).map(|yes| yes.is_some())
}

/// Saves every uncommitted change in the worktree `dir` as one commit on `frank/wip/<lane>` and
/// returns it, or `None` when nothing was uncommitted or the tree already is HEAD's tree. The bool is
/// whether the wip ref holds a saved commit afterwards, written now or by an earlier save. The first
/// parent is HEAD itself, on a branch or detached, so the snapshot replays against the commit its work
/// was made on; the lane branch tip is not a parent. A detached HEAD that no branch or wip tip holds
/// is anchored by a ref, so it outlives the folder. The move is a
/// compare-and-swap on the wip ref, which must not exist on the first save. Untracked
/// `target.partial.*` build output, which tools/build-slot.sh writes beside the target, stays out of
/// the commit, as do the untracked paths matching the `exclude` globs (`lanes.settleExclude`); a
/// tracked file with either name is the lane's and goes in.
pub(super) fn save_dirt(
    dir: &Path,
    lane: &str,
    branch: Option<&str>,
    subject: &str,
    trailer: &str,
    exclude: &[String],
) -> Result<(Option<String>, bool), String> {
    git_out(dir, &["add", "-u"])?;
    let excludes: Vec<String> = exclude
        .iter()
        .filter(|glob| !glob.is_empty())
        .map(|glob| format!(":(exclude,top){glob}"))
        .collect();
    // Cargo output in the worktree is never committed to the wip ref: it stays untracked so the
    // lane's retire and sweep remove it as build output. An ignored target already stays out of
    // `git add -A`, and naming an ignored path as an exclude pathspec would make git refuse the
    // whole add ("paths are ignored by one of your .gitignore files"). Only the untracked folders
    // that git does not ignore are walked (`ls-files --directory`): a cargo target that `git add -A`
    // could take lies in one of them.
    use std::os::unix::ffi::OsStrExt;
    let untracked = git_bytes(
        dir,
        &["ls-files", "-z", "--others", "--exclude-standard", "--directory"],
        &[],
    )?;
    let mut cargo = Vec::new();
    for folder in untracked.split(|byte| *byte == 0).filter(|entry| entry.ends_with(b"/")) {
        let path = dir.join(std::ffi::OsStr::from_bytes(folder));
        super::retire::cargo_output_under(&path, &mut cargo);
    }
    let mut add: Vec<String> = ["add", "-A", "--", ".", ":(exclude,top)target.partial.*"]
        .iter()
        .map(|arg| (*arg).to_owned())
        .collect();
    for rel in cargo.iter().filter_map(|path| path.strip_prefix(dir).ok()) {
        if !git_ignores(dir, rel)? {
            add.push(format!(":(exclude,top,literal){}", rel.display()));
        }
    }
    add.extend(excludes);
    let add_refs: Vec<&str> = add.iter().map(String::as_str).collect();
    git_out(dir, &add_refs)?;
    git_out(dir, &["reset", "-q", "--", ".frank"])?;
    let reference = format!("refs/heads/frank/wip/{lane}");
    let branch = crate::lanes::git_peer::workspace_branch(branch, lane);
    let branch_tip = git_out(dir, &["rev-parse", "--verify", &format!("refs/heads/{branch}")])?
        .trim()
        .to_owned();
    let previous = named_commit(dir, &reference)?;
    let tip = previous.clone().unwrap_or_else(|| branch_tip.clone());
    let head_now = named_commit(dir, "HEAD")?;
    // The first parent is the commit HEAD is on when the snapshot is saved, on a branch or detached. A
    // revive replays the snapshot against that parent alone, so only the uncommitted work comes back.
    let parent = head_now.clone().unwrap_or_else(|| tip.clone());
    let tree = git_out(dir, &["write-tree"])?.trim().to_owned();
    if let Some(head) = &head_now {
        if git_out(dir, &["rev-parse", &format!("{head}^{{tree}}")])?.trim() == tree {
            // Nothing uncommitted, so no snapshot. A detached HEAD that no branch or wip tip holds
            // is anchored by a ref instead, so the lane's own commit outlives its worktree.
            if !is_ancestor(dir, head, &branch_tip)? && !is_ancestor(dir, head, &tip)? {
                git_out(dir, &["update-ref", &format!("refs/frank/detached/{lane}"), head.as_str()])?;
            }
            return Ok((None, previous.is_some()));
        }
    }
    // The earlier save stays a parent, so this save descends from it and the push of the wip ref is a
    // fast-forward. Replay reads only the first parent.
    let mut args = vec!["commit-tree", tree.as_str(), "-p", parent.as_str()];
    if let Some(earlier) = previous.as_deref().filter(|earlier| *earlier != parent) {
        args.extend(["-p", earlier]);
    }
    args.extend(["-m", subject]);
    if !trailer.is_empty() {
        args.extend(["-m", trailer]);
    }
    let commit = git_out(dir, &args)?.trim().to_owned();
    git_out(dir, &["update-ref", &reference, &commit, previous.as_deref().unwrap_or_default()])?;
    Ok((Some(commit), true))
}
