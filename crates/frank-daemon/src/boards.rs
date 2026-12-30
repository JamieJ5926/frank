//! The daemon's board files: one JSON file per parent session under `<daemon dir>/boards/`, the
//! store `frank_lanes::board::BoardStore` names. A save writes the whole board through
//! `frank_fs::durable_write`, so a crash mid-write leaves the previous file. A file whose board has
//! no tasks is left on disk and not loaded into memory.
//!
//! Source: old Frank `crates/frank_session/src/todo_sidecar.rs` (an atomic sidecar beside the
//! transcript, written on every mutation), reshaped to one file per parent session under the
//! daemon directory.

use std::io;
use std::path::{Path, PathBuf};

use frank_lanes::board::{Board, BoardStore, Saved};

/// The directory name, under the daemon directory, holding one board file per parent session.
const BOARDS_DIR: &str = "boards";
/// The file suffix of a board file.
const SUFFIX: &str = ".json";

/// The board directory inside one daemon directory.
pub struct BoardFiles {
    dir: PathBuf,
}

impl BoardFiles {
    pub fn new(daemon_dir: &Path) -> Self {
        Self {
            dir: daemon_dir.join(BOARDS_DIR),
        }
    }

    /// The file for `parent`. The parent id becomes a file name, so an id that cannot be one is
    /// refused here, at the boundary, rather than escaped.
    fn path(&self, parent: &str) -> Result<PathBuf, String> {
        if parent.is_empty() || parent.contains(['/', '\\']) || parent == "." || parent == ".." {
            return Err(format!(
                "board parent {parent:?} is not usable as a file name"
            ));
        }
        Ok(self.dir.join(format!("{parent}{SUFFIX}")))
    }
}

impl BoardStore for BoardFiles {
    fn load(&self) -> Result<Vec<(String, Board)>, String> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("read {}: {error}", self.dir.display())),
        };
        let mut boards = Vec::new();
        for entry in entries {
            let path = entry
                .map_err(|error| format!("read {}: {error}", self.dir.display()))?
                .path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let parent = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| format!("board file {} has no parent id", path.display()))?;
            let bytes = std::fs::read(&path)
                .map_err(|error| format!("read {}: {error}", path.display()))?;
            let saved: Saved = serde_json::from_slice(&bytes)
                .map_err(|error| format!("parse board file {}: {error}", path.display()))?;
            // A lineage-only file: not held in memory, and never deleted.
            if saved.tasks.is_empty() {
                continue;
            }
            boards.push((parent.to_owned(), Board::restore(saved)));
        }
        boards.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(boards)
    }

    fn save(&self, parent: &str, board: &Saved) -> Result<(), String> {
        let path = self.path(parent)?;
        std::fs::create_dir_all(&self.dir)
            .map_err(|error| format!("create {}: {error}", self.dir.display()))?;
        let bytes = serde_json::to_vec(board)
            .map_err(|error| format!("serialize board {parent}: {error}"))?;
        frank_fs::durable_write::durable_write(&path, &bytes)
            .map_err(|error| format!("write {}: {error:#}", path.display()))
    }
}
