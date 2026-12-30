use super::*;
use crate::lanes::runtime::resume::reader_tree_head;

struct ReaderCandidate {
    id: String,
    start_head: Option<String>,
    cwd: Option<PathBuf>,
    project: Option<PathBuf>,
}

#[derive(Default)]
pub(super) struct Resumed {
    pub worktree_lane: Option<String>,
    pub shared_dir: Option<PathBuf>,
    any_branchless: bool,
    readers: Vec<ReaderCandidate>,
}

impl Resumed {
    pub(super) fn reader_tree(&self, workspace_root: &Path) -> Option<(String, String)> {
        self.readers.iter().find_map(|reader| {
            let head = reader.start_head.clone().or_else(|| {
                // Resolving an older lanes root also reads disk, so defer it along with the marker.
                let sources = [reader.cwd.as_deref(), reader.project.as_deref()];
                let root = crate::lane_workspace::lane_root(workspace_root, &sources, &reader.id);
                // A marker with no recorded commit is cut at `HEAD`, as `rebuild` does.
                reader_tree_head(None, &root.join(&reader.id)).map(|head| head.unwrap_or_else(|| "HEAD".to_owned()))
            })?;
            Some((reader.id.clone(), head))
        })
    }

    pub(super) fn shared_lane(&self, workspace_root: &Path) -> bool {
        // A reader with its own detached tree also has no branch, but did not share a checkout.
        self.reader_tree(workspace_root).is_none() && self.any_branchless
    }
}

impl LaneRuntime {
    /// A chain of lanes can write one session. Capture its origins from one roster and archive
    /// snapshot; only probe the filesystem at the decisions that need it.
    pub(super) fn resumed(&self, session: Option<&Path>) -> Resumed {
        let mut resumed = Resumed::default();
        let Some(session) = session else {
            return resumed;
        };
        let orch = self.orch.borrow();
        for lane in orch.rows_for_transcript(session).into_iter().rev() {
            if lane.branch.is_some() {
                if resumed.worktree_lane.is_none() {
                    resumed.worktree_lane = Some(lane.id.clone());
                }
            } else if !resumed.any_branchless {
                // Only the newest branchless row counts, even when its directory is gone.
                resumed.any_branchless = true;
                resumed.shared_dir = lane.cwd.clone();
            }
            if !lane.write && !lane.shares_checkout {
                resumed.readers.push(ReaderCandidate {
                    id: lane.id.clone(),
                    // An archived row carries no start head of its own.
                    start_head: orch.lane_or_archived(&lane.id).and_then(|row| row.start_head.clone()),
                    cwd: lane.cwd.clone(),
                    project: lane.project.clone(),
                });
            }
        }
        resumed
    }
}
