//! The tracked-file listings a `task` call reads for each run directory and each Target directory.

use super::brief_check;
use std::path::PathBuf;

/// The run-directory listing of each directory, and the listing of each Target directory (the item's repo, else its run
/// directory). A Target equal to its run directory is `None`, so it is not read twice; the caller falls back to the run listing.
pub(super) fn tracked_listings(run_dirs: &[PathBuf], targets: &[PathBuf]) -> (Vec<Option<brief_check::Tracked>>, Vec<Option<brief_check::Tracked>>) {
    let run = run_dirs.iter().map(|dir| brief_check::tracked_at(dir)).collect();
    let target = run_dirs.iter().zip(targets).map(|(dir, target)| if target == dir { None } else { brief_check::tracked_at(target) }).collect();
    (run, target)
}
