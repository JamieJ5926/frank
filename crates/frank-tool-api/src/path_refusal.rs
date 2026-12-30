//! The path seam a file tool runs on the exact path it is about to open, read or walk. The session
//! index refuses its own database, its sidecars and a rebuilt copy, by name or by identity.
//! `frank-archive` implements this trait over the index location (unit 9.6); a host that opens no
//! index passes no refuser at all. An error from `refuse` stops the call: a path the index cannot be
//! located for is refused, never passed.

use std::fs::FileType;
use std::path::Path;

/// One entry of a directory walk, with what the walker's directory read already told it.
#[derive(Clone, Copy)]
pub struct WalkEntry<'a> {
    pub path: &'a Path,
    /// The inode the directory entry names, or `None` when the walker has none.
    pub ino: Option<u64>,
    /// The entry's own type (a symlink is a symlink), or `None` when the walker has none.
    pub file_type: Option<FileType>,
}

/// The refusal of one walk: true means the walk skips the entry.
pub type WalkRefusal = Box<dyn Fn(WalkEntry<'_>) -> bool + Send + Sync>;

pub trait PathRefusal {
    /// `Ok(())` when a tool may use `path`; an error that names the refused path otherwise.
    fn refuse(&self, path: &Path) -> anyhow::Result<()>;

    /// The answer `refuse` gives for each entry of one walk. The state it re-derives per call is
    /// taken when the walk starts, and an entry's metadata is read only when what the walker
    /// already knows cannot answer.
    fn walk_refusal(&self) -> WalkRefusal;
}
