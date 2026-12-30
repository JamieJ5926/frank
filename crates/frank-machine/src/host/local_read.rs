//! This machine's stat and reads, synchronous, so a caller can run its own checks and the open
//! together on one blocking thread. `LocalHost` answers through these too.
//!
//! Source: crates/frank-machine/src/host.rs (`LocalHost::stat`, `read_file`, `read_window`).

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind};
use std::path::Path;

use anyhow::{Context, Result, bail};

use super::{FileStat, LineWindow, LineWindowBuilder, LineWindowSpec, WINDOW_CHUNK_BYTES, kind_of};

/// [`super::ToolHost::stat`] on this machine. A symlink is reported, not followed.
pub fn stat_local(path: &Path) -> Result<Option<FileStat>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(FileStat {
            kind: kind_of(&meta.file_type()),
            len: if meta.file_type().is_file() {
                meta.len()
            } else {
                0
            },
        })),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot stat {}", path.display())),
    }
}

fn ensure_regular_file(path: &Path) -> Result<()> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(()),
        Ok(_) => bail!("cannot read {}: not a regular file", path.display()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// [`super::ToolHost::read_file`] on this machine.
pub fn read_local(path: &Path) -> Result<Vec<u8>> {
    ensure_regular_file(path)?;
    std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))
}

/// [`super::ToolHost::read_window`] on this machine: the file streams, never held whole.
pub fn read_window_local(path: &Path, spec: LineWindowSpec) -> Result<LineWindow> {
    ensure_regular_file(path)?;
    let file = File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut reader = BufReader::with_capacity(WINDOW_CHUNK_BYTES, file);
    let mut window = LineWindowBuilder::new(path, spec);
    loop {
        let chunk = reader
            .fill_buf()
            .with_context(|| format!("cannot read {}", path.display()))?;
        if chunk.is_empty() {
            break;
        }
        window.feed(chunk)?;
        let used = chunk.len();
        reader.consume(used);
    }
    window.finish()
}
