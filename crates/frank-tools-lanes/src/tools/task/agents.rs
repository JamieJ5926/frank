//! The children one session started, recorded beside their session files. `hub list_agents` reads
//! the ledger, so a child a daemon restart forgot still shows, and `write agent://<id>` revives a
//! finished child from the session file the ledger names.
//!
//! One line per event, appended in the calling session's directory: `<session stem>/agents.jsonl`.
//! A line that does not parse is skipped, so a torn write from a crash costs one event, not the
//! ledger.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::child::TaskTranscript;
use crate::spawn_host::SpawnHost;
use frank_archive::child_ledger::{FILE_NAME, Record, read};
use frank_session::session::SessionManager;
use frank_lanes::children::{ChildResult, ChildStatus};

/// The ledger directory of the session file at `path`: its name with the extension removed.
pub(super) fn dir_of_path(path: &Path) -> PathBuf {
    path.with_extension("")
}

/// The ledger directory of the session `session` journals to; `None` when it saves no file.
pub fn dir_of(session: &SessionManager) -> Option<PathBuf> {
    session.path().map(dir_of_path)
}

/// Writes a delivered line for each of `ids` into the ledger in `dir`. A ledger that will not
/// write is a warning, never a failed delivery.
pub fn note_delivered<'a>(
    host: &dyn SpawnHost,
    dir: &Path,
    ids: impl IntoIterator<Item = &'a str>,
) {
    let at = now_ms();
    for id in ids {
        let record = Record::Delivered {
            id: id.to_owned(),
            at,
        };
        if let Err(error) = append(dir, &record) {
            host.print_warnings(&[format!("children ledger: {error:#}")]);
        }
    }
}

/// Appends one event to the ledger in `dir`, creating the directory.
pub fn append(dir: &Path, record: &Record) -> Result<()> {
    let path = dir.join(FILE_NAME);
    frank_fs::durable_write::create_dir_all_private(dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    file.write_all(line.as_bytes())
        .with_context(|| format!("cannot append to {}", path.display()))
}

/// Folds one `task` result's rows into a session's roster, matched by child id so a later result
/// (a `task` wait, or the settle updates after the spawn) updates its row and leaves the rest.
/// Rows an old session wrote with no id carry no key, so a result of those replaces the roster. A
/// slimmed row carries no transcript, so a held row keeps its path.
pub fn merge_roster(roster: &mut Vec<ChildResult>, update: Vec<ChildResult>) {
    if update.iter().any(|row| row.id.as_str().is_empty()) {
        *roster = update;
        return;
    }
    for row in update {
        match roster.iter_mut().find(|held| held.id == row.id) {
            Some(held) => {
                let mut row = row;
                row.transcript = row.transcript.or_else(|| held.transcript.take());
                *held = row;
            }
            None => roster.push(row),
        }
    }
}

/// Sets each roster row's transcript to the path its id names in a tick's transcript list.
pub fn note_transcripts(roster: &mut [ChildResult], transcripts: &[TaskTranscript]) {
    for transcript in transcripts {
        if let Some(row) = roster.iter_mut().find(|row| row.id == transcript.id) {
            row.transcript = Some(transcript.transcript.clone());
        }
    }
}

/// Settles the roster rows a restart left `running`, from the ledger beside `session_file`. A
/// tool result is a snapshot from the spawn, so a child that finished later never reached it.
pub fn settle_roster(roster: &mut [ChildResult], session_file: &Path) {
    if roster.iter().all(|row| row.status != ChildStatus::Running) {
        return;
    }
    let ledger = read(&session_file.with_extension(""));
    for row in roster
        .iter_mut()
        .filter(|row| row.status == ChildStatus::Running)
    {
        let Some(entry) = ledger.iter().find(|entry| entry.id == row.id.as_str()) else {
            continue;
        };
        let Some(status) = ChildStatus::from_word(&entry.status) else {
            continue;
        };
        row.status = status;
        row.error.clone_from(&entry.error);
        if let Some(model) = &entry.model {
            row.model.clone_from(model);
        }
        if entry.transcript.is_some() {
            row.transcript.clone_from(&entry.transcript);
        }
        row.duration_ms = entry.duration_ms.unwrap_or(row.duration_ms);
    }
}

/// Milliseconds since the Unix epoch, the ledger's `at`.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            elapsed.as_millis().try_into().unwrap_or(u64::MAX)
        })
}
