//! The daemon's scheduled `git gc --auto` on the repository it runs in, with `gc.autoDetach=false`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;

/// A process whose command line contains one of these is a running gate or landing, which the
/// skip guard leaves alone.
const BUSY: &[&str] = &[
    "frank-factory gate",
    "frank-factory.",
    "frank-factory land",
    "frank land ",
    "land-batch.sh",
    "land-branch.sh",
    "root-land.sh",
];

/// Start the interval. Do nothing when `daemon.gitGcSecs` is `0`, or when `agent_dir` is a scratch
/// or lane-scoped one: such a daemon's `cwd` can be a worktree of a real repository, and it can be
/// killed with its `git gc` still holding ref locks. The first pass runs once
/// `daemon.gitGcSecs` has passed since the last run that succeeded in this repository, at once when
/// there is none; later passes are `daemon.gitGcSecs` apart, or `daemon.gitGcRetrySecs` apart
/// after a skipped pass. Each pass runs `git gc --auto` with `gc.autoDetach=false`: it repacks
/// only when git's own thresholds ask for it (`gc.auto` loose objects, `gc.autoPackLimit` packs),
/// instead of rewriting the whole repository's packs on every pass, and `gc.autoDetach=false`
/// keeps the thread waiting so the marker records the pass only after it finished.
pub fn start(setup: Arc<Setup>, agent_dir: &Path, cwd: PathBuf) {
    let daemon = setup.global_only.settings.get::<DaemonSettings>();
    let secs = daemon.git_gc_secs;
    let retry_secs = daemon.git_gc_retry_secs;
    if secs == 0
        || frank_settings::daemon::is_scratch(agent_dir)
        || frank_settings::daemon::is_lane_scoped(agent_dir)
    {
        return;
    }
    let retry = if retry_secs == 0 { secs } else { retry_secs };
    let thread = std::thread::Builder::new()
        .name("frank-git-gc".to_owned())
        .spawn(move || {
            // The marker's mtime is the last run that succeeded, so a reload or restart does not
            // run it again early.
            let marker = marker(&cwd);
            if let Some(marker) = &marker {
                std::thread::sleep(due_in(marker, Duration::from_secs(secs)));
            }
            loop {
                let mut skipped = false;
                let running = crate::lane_workspace::retire::any_command_line(|line| {
                    BUSY.iter().any(|needle| line.contains(needle))
                });
                if let Some(busy) = running {
                    if busy {
                        eprintln!("frank-daemon: git gc: skipped: gate or landing running");
                        skipped = true;
                    } else {
                        match Command::new("git").args(["-c", "gc.autoDetach=false", "gc", "--auto"]).current_dir(&cwd).status() {
                            Ok(status) => {
                                eprintln!("frank-daemon: git gc: {status}");
                                // The content only has to be non-empty: writing it moves the mtime.
                                if status.success()
                                    && let Some(marker) = &marker
                                    && let Err(error) = std::fs::write(marker, "git gc\n")
                                {
                                    eprintln!(
                                        "frank-daemon: git gc: cannot record the run in {}: {error}",
                                        marker.display()
                                    );
                                }
                            }
                            Err(error) => eprintln!("frank-daemon: git gc: failed: {error}"),
                        }
                    }
                } else {
                    eprintln!("frank-daemon: git gc: skipped: process list unavailable");
                    skipped = true;
                }
                std::thread::sleep(Duration::from_secs(if skipped { retry } else { secs }));
            }
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to run git gc: {error}");
    }
}

/// `frank-git-gc` in the git directory of the repository at `cwd`, which its worktrees share.
/// `None` when `cwd` is in no repository.
fn marker(cwd: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(cwd)
        .output()
        .ok()?;
    let dir = String::from_utf8(output.stdout).ok()?;
    // git prints the directory relative to `cwd` or absolute; `join` takes both.
    output
        .status
        .success()
        .then(|| cwd.join(dir.trim_end_matches('\n')).join("frank-git-gc"))
}

/// The rest of `every` since `marker` was written. Zero when it is missing, unreadable or dated in
/// the future.
fn due_in(marker: &Path, every: Duration) -> Duration {
    std::fs::metadata(marker)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .map_or(Duration::ZERO, |age| every.saturating_sub(age))
}
