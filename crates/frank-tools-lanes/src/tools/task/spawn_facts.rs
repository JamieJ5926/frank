//! The lane facts a `task` spawn records: the deliverable and target repository its item names, and the
//! brief lines that tell the child them.

use std::path::{Path, PathBuf};

use frank_archive::session_archive::archive_path;
use frank_archive::session_archive::lane_facts::{
    DeliverableKind, LaneFacts, QueuedWrite, queue_write, submit_lane_facts,
};
use frank_settings::session_search::SessionSearchSettings;

use super::params::{TaskItem, agent_of, non_empty, repo_dir, same_repository};
use crate::spawn_host::SpawnSource;

/// The names `deliverable` accepts.
pub(super) use frank_loader::DELIVERABLE_NAMES;

/// The deliverable a spawned item names, else its seat's role default, or `None` when neither names one.
fn deliverable_of(
    item: &TaskItem,
    seat_default: Option<&str>,
) -> std::result::Result<Option<DeliverableKind>, String> {
    let Some(name) = item.deliverable.as_deref().or(seat_default) else {
        return Ok(None);
    };
    DeliverableKind::parse(name).map(Some).ok_or_else(|| {
        format!(
            "unknown deliverable \"{name}\"; valid values: {}",
            DELIVERABLE_NAMES.join(", ")
        )
    })
}

/// The deliverable a spawned item is: the kind it names, else its seat's role default
/// (`seat_default`), else `code` when its seat is a writer and `research` when it is read-only, the
/// same derivation the brief's `deliverable:` line uses. An unknown name is refused here, and
/// `code` on a read-only seat is refused, whether the item or the role names it.
fn deliverable_of_item(
    item: &TaskItem,
    seat_default: Option<&str>,
    writer: bool,
) -> std::result::Result<DeliverableKind, String> {
    match deliverable_of(item, seat_default)? {
        Some(DeliverableKind::Code) if !writer => Err(format!(
            "the read-only seat \"{}\" cannot have deliverable code: use research or verify, or omit deliverable",
            agent_of(item)
        )),
        Some(kind) => Ok(kind),
        None if writer => Ok(DeliverableKind::Code),
        None => Ok(DeliverableKind::Research),
    }
}

/// The target repository a task item names, or the run directory `dir` when it names none. A machine item
/// runs on another machine, where the caller's folder means nothing, so a blank repo refuses it here, before
/// the child spawns.
fn repo_of(item: &TaskItem, dir: &Path) -> std::result::Result<String, String> {
    match non_empty(item.repo.as_deref()) {
        Some(repo) => Ok(repo.to_owned()),
        None if item.machine.is_none() => Ok(dir.display().to_string()),
        None => Err("a machine task item names no repo: set repo to the repository its work goes to".to_owned()),
    }
}

/// The `repo` a brief names for an item that runs in `dir`: `dir` itself when the item's repo is a checkout
/// of the same git repository (a shared or linked-worktree child runs there, not in the main checkout), else
/// the item's own repo. The daemon substitutes the allocated worktree for `dir` when it creates one.
/// A machine item keeps its raw repo. A blank repo on a machine item is refused here.
fn brief_repo_of(item: &TaskItem, dir: &Path) -> std::result::Result<String, String> {
    let repo = repo_of(item, dir)?;
    if item.machine.is_none() && repo_dir(item).is_some_and(|path| same_repository(path, dir)) {
        return Ok(dir.display().to_string());
    }
    Ok(repo)
}

/// Pushes the research section, when there is one, then the `deliverable` and `repo` lines the item
/// names onto the child's `goal`. The `repo` line names the run directory `dir` (see `brief_repo_of`). An
/// item that names no deliverable takes its seat's role default (`seat_default`); with neither, a writer
/// seat defaults to `deliverable: code` and a read-only seat to `deliverable: research`; the yield guard
/// reads that line. An unknown deliverable and `deliverable: code` on a read-only seat are refused here,
/// before the child spawns.
pub(super) fn brief_lines(
    goal: &mut String,
    research: Option<String>,
    item: &TaskItem,
    seat_default: Option<&str>,
    writer: bool,
    dir: &Path,
) -> std::result::Result<(), String> {
    if let Some(section) = research {
        goal.push('\n');
        goal.push_str(&section);
    }
    goal.push_str(&deliverable_of_item(item, seat_default, writer)?.brief_line());
    let repo = brief_repo_of(item, dir)?;
    goal.push_str(&format!("\nrepo: {repo}"));
    Ok(())
}

/// The deliverable and target repository of one spawned lane, owned, so it is handed to the archive's facts
/// writer from a blocking thread.
pub(super) struct Pending {
    agent_dir: PathBuf,
    search: SessionSearchSettings,
    lane: String,
    facts: LaneFacts,
}

/// The values a write for the spawned `lane` needs, read from `source`'s current host. `seat_default`
/// and `writer` are the seat's role default and scope the brief's `deliverable:` line was written
/// with, so the facts carry the same kind.
pub(super) fn pending(
    source: &dyn SpawnSource,
    lane: &str,
    item: &TaskItem,
    seat_default: Option<&str>,
    writer: bool,
    dir: &Path,
) -> Pending {
    // start_child refuses an unknown deliverable and a blank machine repo before it spawns, so these parses cannot fail here.
    let facts = LaneFacts {
        deliverable_kind: deliverable_of_item(item, seat_default, writer).ok(),
        target_repo: repo_of(item, dir).ok(),
        ..Default::default()
    };
    let host = source.current();
    Pending {
        agent_dir: host.agent_dir().to_path_buf(),
        search: host.settings().get::<SessionSearchSettings>().clone(),
        lane: lane.to_owned(),
        facts,
    }
}

impl Pending {
    /// Hands this lane's facts to the archive's one facts writer, which keeps them while the archive is
    /// locked; does not wait for the write. Blocking context only. Returns the warning the caller prints,
    /// naming the lane, when the archive path does not resolve.
    fn write(self, queued: QueuedWrite) -> Option<String> {
        let path = match archive_path(&self.agent_dir, self.search.archive_path.as_deref()) {
            Ok(path) => path,
            Err(error) => return Some(format!("lane {} spawn facts: {error:#}", self.lane)),
        };
        submit_lane_facts(&path, self.search.archive_busy_timeout_ms, self.lane, self.facts, queued);
        None
    }
}

/// Submits each spawned child's facts from one blocking thread and returns the warnings. The writes themselves run
/// on the archive's facts writer, so the spawn does not wait for a locked database.
pub(super) async fn write_batch(pending: Vec<Pending>) -> Vec<String> {
    if pending.is_empty() {
        return Vec::new();
    }
    // Each is counted from here until written, so a reload or handover waits for it (lane_facts::await_pending_writes).
    let pending: Vec<_> = pending.into_iter().map(|item| (item, queue_write())).collect();
    tokio::task::spawn_blocking(move || {
        pending
            .into_iter()
            .filter_map(|(item, queued)| item.write(queued))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_else(|error| vec![format!("spawn facts: {error}")])
}
