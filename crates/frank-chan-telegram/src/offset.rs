use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct Stored {
    offset: i64,
}

pub(crate) fn read(path: &Path) -> Result<i64> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(e).with_context(|| format!("read offset file {}", path.display()));
        }
    };
    let stored: Stored = serde_json::from_slice(&raw)
        .with_context(|| format!("corrupt offset file {}", path.display()))?;
    Ok(stored.offset)
}

// Write to a sibling and rename: a crash leaves the old offset or the new one, never a torn file.
pub(crate) fn write(path: &Path, next: i64) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(dir).with_context(|| format!("create offset dir {}", dir.display()))?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let body = serde_json::to_vec(&Stored { offset: next })?;
    let mut file =
        fs::File::create(&tmp).with_context(|| format!("create offset file {}", tmp.display()))?;
    file.write_all(&body)?;
    file.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("rename offset file {}", path.display()))?;
    Ok(())
}
