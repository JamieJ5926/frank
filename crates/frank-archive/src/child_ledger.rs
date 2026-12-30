//! The child ledger a session's `task` tool writes: the children one session started, recorded
//! beside their session files. This module reads that ledger; the task tool owns the write half.
//!
//! One line per event, appended in the calling session's directory: `<session stem>/agents.jsonl`.
//! A line that does not parse is skipped, so a torn write from a crash costs one event, not the
//! ledger.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The ledger's file name, inside the calling session's directory.
pub const FILE_NAME: &str = "agents.jsonl";

/// The status a child shows when the ledger holds its start but no end: its lane never settled.
pub const UNFINISHED: &str = "unfinished";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Record {
    /// The child was given a daemon lane. `model` is the model its task item named, if any.
    /// `label` is the explicit name its task item gave, if any; a derived label is never written.
    Start {
        id: String,
        lane: String,
        seat: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        at: u64,
    },
    /// The child's lane ended.
    End {
        id: String,
        seat: String,
        status: String,
        model: String,
        /// The child's session file, as a name in this directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcript: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        at: u64,
    },
    /// The child's result reached the parent's session. The wake turn's sink writes one per envelope
    /// in the journaled batch; the `task` claim paths (`task` wait, `hub` wait, `vibe_wait` or a
    /// read-back) write theirs at claim. It belongs to the run the latest start before it names.
    Delivered { id: String, at: u64 },
}

/// One child as the ledger has it: its latest start and its latest end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildEntry {
    pub id: String,
    pub seat: String,
    pub lane: Option<String>,
    /// The word its lane ended with, or [`UNFINISHED`] when no end was written.
    pub status: String,
    pub model: Option<String>,
    /// The model its latest start line named, if the task item named one. Unlike `model`, which
    /// is the model its run ended with, this is what a revive must launch on.
    pub named_model: Option<String>,
    /// The explicit label its latest start line named, if the caller named the child.
    pub label: Option<String>,
    pub transcript: Option<PathBuf>,
    pub error: Option<String>,
    pub at: u64,
    /// When its latest start line was written (`at` of that Start). It stays put when the End
    /// record moves `at` to the end time. With no start line it is the end time.
    pub started: u64,
    /// Milliseconds from its start to its end; `None` while no end was written.
    pub duration_ms: Option<u64>,
    /// How many start lines the ledger holds for this id: one per run.
    pub starts: usize,
    /// Whether a delivered line follows the latest start, so the latest run's result reached the
    /// parent.
    pub delivered: bool,
    /// Whether the ledger holds any delivered line for this id. Without one it was written before
    /// the event existed, and only the journal can say what reached the parent.
    pub ledgered: bool,
}

/// The ledger's events in order, skipping blank and unparseable lines.
fn records(text: &str) -> impl Iterator<Item = Record> + '_ {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Record>(line).ok())
}

/// The id of every child [`read`] would return for `dir`, repeated once per start or end line. It
/// reads the ledger alone, never the daemon's lane files.
pub fn ids(dir: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(dir.join(FILE_NAME)) else {
        return Vec::new();
    };
    records(&text)
        .filter_map(|record| match record {
            Record::Start { id, .. } | Record::End { id, .. } => Some(id),
            Record::Delivered { .. } => None,
        })
        .collect()
}

/// Every child the ledger in `dir` holds, in the order of its first start. Latest event wins, and
/// an id with no start line still shows when an end line names it.
pub fn read(dir: &Path) -> Vec<ChildEntry> {
    let Ok(text) = std::fs::read_to_string(dir.join(FILE_NAME)) else {
        return Vec::new();
    };
    let mut entries: Vec<ChildEntry> = Vec::new();
    // Each id's position in `entries`. Entries are only appended, so a position stays valid.
    let mut index: HashMap<String, usize> = HashMap::new();
    for record in records(&text) {
        match record {
            Record::Start {
                id,
                lane,
                seat,
                model,
                label,
                at,
            } => match index.get(&id) {
                Some(&i) => {
                    let entry = &mut entries[i];
                    entry.seat = seat;
                    entry.lane = Some(lane);
                    entry.named_model = model;
                    entry.label = label;
                    entry.at = at;
                    entry.started = at;
                    entry.duration_ms = None;
                    entry.starts += 1;
                    entry.delivered = false;
                }
                None => {
                    index.insert(id.clone(), entries.len());
                    entries.push(ChildEntry {
                        id,
                        seat,
                        lane: Some(lane),
                        status: UNFINISHED.to_owned(),
                        model: None,
                        named_model: model,
                        label,
                        transcript: None,
                        error: None,
                        at,
                        started: at,
                        duration_ms: None,
                        starts: 1,
                        delivered: false,
                        ledgered: false,
                    });
                }
            },
            Record::Delivered { id, .. } => {
                if let Some(&i) = index.get(&id) {
                    let entry = &mut entries[i];
                    entry.delivered = true;
                    entry.ledgered = true;
                }
            }
            Record::End {
                id,
                seat,
                status,
                model,
                transcript,
                error,
                at,
            } => match index.get(&id) {
                Some(&i) => {
                    let entry = &mut entries[i];
                    entry.seat = seat;
                    entry.status = status;
                    entry.model = Some(model).filter(|model| !model.is_empty());
                    entry.transcript = transcript.map(|name| dir.join(name));
                    entry.error = error;
                    entry.duration_ms = Some(at.saturating_sub(entry.at));
                    entry.at = at;
                }
                None => {
                    index.insert(id.clone(), entries.len());
                    entries.push(ChildEntry {
                        id,
                        seat,
                        lane: None,
                        status,
                        model: Some(model).filter(|model| !model.is_empty()),
                        named_model: None,
                        label: None,
                        transcript: transcript.map(|name| dir.join(name)),
                        error,
                        at,
                        started: at,
                        duration_ms: Some(0),
                        starts: 0,
                        delivered: false,
                        ledgered: false,
                    });
                }
            },
        }
    }
    entries
}

