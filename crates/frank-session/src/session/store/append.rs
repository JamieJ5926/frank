use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;

use anyhow::{Context as _, Result};

use super::super::store_caps::rehydrate_for_append;
use super::parse::load_file;

/// A session file open for append and the offset its end is at. The transcript writer thread owns
/// one per path it has written, and drops it when the manager resets the file after a rewrite.
pub(super) struct AppendHandle {
    pub(super) file: File,
    pub(super) end: u64,
}

/// Opens the session file at `path` for append and runs the tail check once: a torn last line is cut,
/// and a complete last entry without its newline gets one. The end offset is read after that repair.
/// The caller holds the write lease, so the sweep cannot compress the file while it is rehydrated.
pub(super) fn open_append(path: &Path) -> Result<AppendHandle> {
    rehydrate_for_append(path)?;
    let file = OpenOptions::new()
        .read(true)
        .append(true)
        .open(path)
        .with_context(|| format!("appending to session file {}", path.display()))?;
    // A line cut short after this manager's load would fuse with the new line. The tail is repaired
    // the way `load` repairs it: a torn line is cut and a complete entry without its newline gets one.
    let len = file
        .metadata()
        .with_context(|| format!("reading session file {}", path.display()))?
        .len();
    let mut last = [0_u8];
    if len > 0 {
        file.read_exact_at(&mut last, len - 1)
            .with_context(|| format!("reading session file {}", path.display()))?;
        if last[0] != b'\n' {
            load_file(path, true)?;
        }
    }
    // Another writer may have extended the file past this manager's last span. The line starts at
    // the current end, so its bytes are kept.
    let end = file
        .metadata()
        .with_context(|| format!("reading session file {}", path.display()))?
        .len();
    Ok(AppendHandle { file, end })
}
