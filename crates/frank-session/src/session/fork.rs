//! Prefix fork at a seq: the child holds the root-to-entry path under a new session file.
//! Source: earlier Frank release/crates/frank_session/src/fork_at.rs (`clamp_at_seq`, `fork_at_seq`) and
//! fork.rs (`fork_session`). The donor snaps to turn boundaries; this port clamps to the entry at
//! the requested seq, or the last entry when the seq is past the end.

use std::cell::Cell;
use std::path::PathBuf;

use anyhow::Result;

use super::store::{SessionManager, delete_session_files, flush_transcript_writer};

/// Owns the files of the copy a `--fork` start makes. Dropped before [`ForkCopyGuard::keep`], it
/// removes the copy with every file beside it (todo list, write lease). The copy's name is new, so
/// all of them were made for it, and the source is never touched.
#[derive(Debug)]
pub struct ForkCopyGuard {
    path: PathBuf,
    kept: Cell<bool>,
}

impl ForkCopyGuard {
    /// Guards the copy just written at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            kept: Cell::new(false),
        }
    }

    /// The start worked, or the daemon may hold the copy from now on: it stays.
    pub fn keep(&self) {
        self.kept.set(true);
    }

    /// Whether [`ForkCopyGuard::keep`] is in force.
    pub fn kept(&self) -> bool {
        self.kept.get()
    }

    /// The daemon refused the open, so it holds no copy and the guard removes it on drop.
    pub fn discard(&self) {
        self.kept.set(false);
    }
}

impl Drop for ForkCopyGuard {
    fn drop(&mut self) {
        if !self.kept.get() {
            // A queued append would otherwise write the file again after its removal.
            flush_transcript_writer();
            // Best effort: the start's own error is the one to report.
            delete_session_files(&self.path).ok();
        }
    }
}

/// The result of forking a session at a seq.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkAt {
    /// The child session file, or `None` when the path holds no conversation to persist.
    pub path: Option<PathBuf>,
    /// The seq the child was cut at, after clamping; `0` when the child holds no entries.
    pub seq: usize,
    /// The id of the session the fork was taken from.
    pub parent_id: String,
}

/// The id of the entry a fork at `seq` ends on: `seq` itself, or the last entry when `seq` is past
/// the end. `None` when the session is empty or `seq` is `0`.
fn clamp_at_seq(manager: &SessionManager, seq: usize) -> Option<&str> {
    let at = seq.min(manager.entry_count());
    if at == 0 {
        return None;
    }
    manager.seq_id(at)
}

/// Forks the session at `seq` into a child file holding the path up to the clamped entry,
/// carrying the lane name onto the child only when `keep_lane`: the chat knows whether it
/// is a lane chat, so a root chat passes `false`.
pub fn fork_at_keep_lane(manager: &mut SessionManager, seq: usize, keep_lane: bool) -> Result<ForkAt> {
    let parent_id = manager.header().id.clone();
    let effective = seq.min(manager.entry_count());
    let clamped = clamp_at_seq(manager, seq).map(str::to_owned);
    let path = match clamped {
        Some(leaf) => manager.create_branched_session_keep_lane(&leaf, keep_lane)?,
        None => manager.new_child_session_keep_lane(keep_lane)?,
    };
    Ok(ForkAt {
        path,
        seq: effective,
        parent_id,
    })
}
