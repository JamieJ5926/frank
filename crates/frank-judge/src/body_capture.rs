//! Raw-body capture for judge parse failures.
//!
//! A judge transports two different ways: the Jev HTTP API and an
//! OpenAI-compatible chat completion. Both can hand back a body the parser
//! cannot read. When that happens the body is the only evidence of what the
//! judge actually said, so it is written to a sidecar and its path is named in
//! the error rather than dropped into a message string.
//!
//! One writer serves both transports. A second implementation would drift on
//! naming and on where an unanchored call lands.

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Directory for bodies when no session file anchors the run.
pub const BODY_DIR_ENV: &str = "FRANK_JUDGE_BODY_DIR";

/// Session file name used when nothing anchors the run.
const FALLBACK_STEM: &str = "judge-session";

/// Write one raw judge body and return the path it landed at.
///
/// Resolution order:
/// 1. `anchor`, the session JSONL the caller is writing (sidecar sits beside it);
/// 2. [`BODY_DIR_ENV`], for callers with no session file;
/// 3. the system temp directory.
///
/// The file name is `{stem}.judge-body-{nanos}.txt`, where `stem` is the
/// anchor's file name. Distinct nanoseconds keep two failures in one run from
/// overwriting each other. The file is owner-only on Unix and an existing file
/// is never overwritten: a taken name moves on to the next nanosecond value.
pub fn write_body_sidecar(bytes: &[u8], anchor: Option<&Path>) -> std::io::Result<PathBuf> {
    let resolved = anchor.map(Path::to_path_buf).or_else(env_anchor);
    let (dir, stem) = match resolved.as_deref() {
        Some(p) => {
            let dir = p
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let stem = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| FALLBACK_STEM.to_string());
            (dir.to_path_buf(), stem)
        }
        None => (std::env::temp_dir(), FALLBACK_STEM.to_string()),
    };
    std::fs::create_dir_all(&dir)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut nanos = now_nanos();
    loop {
        let path = dir.join(format!("{stem}.judge-body-{nanos}.txt"));
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(bytes)?;
                return Ok(path);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => nanos += 1,
            Err(e) => return Err(e),
        }
    }
}

fn env_anchor() -> Option<PathBuf> {
    let dir = std::env::var_os(BODY_DIR_ENV)?;
    if dir.is_empty() {
        return None;
    }
    Some(PathBuf::from(dir).join(FALLBACK_STEM))
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

