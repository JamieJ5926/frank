//! The handoff note file: the summary a handoff writes beside the sessions, and the newest one a
//! new session in the project loads.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use frank_fmt::tokens::count_tokens_exact;
use frank_fs::durable_write::{create_dir_all_private, durable_write_private};
use frank_fs::path_utils::resolve_to_cwd;

use super::store::{default_session_dir, session_timestamp_name};
use frank_settings::handoff::HandoffSettings;

/// A note file a new session loads: its path, its text, and the tokens the text counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffNote {
    pub path: PathBuf,
    pub content: String,
    pub tokens: u64,
}

/// The directory handoff notes go in. An empty `handoff.dir` is the project's session directory
/// for `cwd`; otherwise the setting resolves as `session_dir` resolves its path: relative to `cwd`,
/// with `~` expanded.
pub fn dir(settings: &HandoffSettings, cwd: &Path, sessions_root: &Path) -> Result<PathBuf> {
    if settings.dir.is_empty() {
        let cwd_text = cwd
            .to_str()
            .with_context(|| format!("working directory {} is not UTF-8", cwd.display()))?;
        return Ok(default_session_dir(cwd_text, sessions_root));
    }
    resolve_to_cwd(&settings.dir, cwd)
}

/// The note's file name: `<timestamp>_<session_id>.md`, the timestamp escaped as session files
/// escape theirs.
pub fn file_name(now: DateTime<Utc>, session_id: &str) -> String {
    let timestamp = session_timestamp_name(&now.to_rfc3339_opts(SecondsFormat::Millis, true));
    format!("{timestamp}_{session_id}.md")
}

/// Writes `text` as the note of `session_id` into `dir`, creating `dir` first, and returns its path.
pub fn write(dir: &Path, session_id: &str, text: &str) -> io::Result<PathBuf> {
    create_dir_all_private(dir)?;
    let path = dir.join(file_name(Utc::now(), session_id));
    durable_write_private(&path, text.as_bytes()).map_err(io::Error::other)?;
    Ok(path)
}

/// Whether `name` has the shape `file_name` writes: the escaped UTC millisecond timestamp, `_`, the
/// session id, `.md`. A date-named `.md` a user drops in the directory is not a note.
fn is_note_name(name: &str) -> bool {
    const SHAPE: &[u8] = b"dddd-dd-ddTdd-dd-dd-dddZ";
    let Some(stem) = name.strip_suffix(".md") else {
        return false;
    };
    let Some((timestamp, id)) = stem.split_once('_') else {
        return false;
    };
    timestamp.len() == SHAPE.len()
        && !id.is_empty()
        && timestamp
            .bytes()
            .zip(SHAPE)
            .all(|(byte, shape)| match shape {
                b'd' => byte.is_ascii_digit(),
                other => byte == *other,
            })
}

/// The newest note in `dir`: a note name (`is_note_name`), the greatest name winning. The timestamp
/// leads the name, so the greatest name is the latest note.
pub fn newest(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_note_name(name))
        .max()
        .map(|name| dir.join(name))
}

/// The newest note in `dir`, read and counted, or `None` when there is none or it cannot be read.
pub fn load(dir: &Path) -> Option<HandoffNote> {
    let path = newest(dir)?;
    let content = fs::read_to_string(&path).ok()?;
    let tokens = count_tokens_exact(&content) as u64;
    Some(HandoffNote {
        path,
        content,
        tokens,
    })
}
