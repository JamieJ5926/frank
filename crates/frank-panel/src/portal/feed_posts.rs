//! Helpers for the portal's lasting feed: the cursor that pages it and the reply counts kept in memory.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use super::Portal;
use super::thread as threads;

/// A place in the feed: the time and id of a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub at: u64,
    pub id: String,
}

impl Cursor {
    /// Reads a cursor written as `<at>:<id>`.
    pub fn parse(text: &str) -> Option<Cursor> {
        let (at, id) = text.split_once(':')?;
        let at = at.parse().ok()?;
        if id.is_empty() {
            return None;
        }
        Some(Cursor {
            at,
            id: id.to_owned(),
        })
    }

    /// A row's cursor: its time, a colon and its id.
    pub fn of(at: u64, id: &str) -> String {
        format!("{at}:{id}")
    }

    /// Whether the row `(at, id)` stands before this cursor in newest-first order.
    pub fn older(&self, at: u64, id: &str) -> bool {
        (at, id) < (self.at, self.id.as_str())
    }

    /// Whether the row `(at, id)` stands after this cursor in newest-first order.
    pub fn newer(&self, at: u64, id: &str) -> bool {
        (at, id) > (self.at, self.id.as_str())
    }
}

/// How many replies each of `ids` has. The shared `replies.jsonl` is kept in memory and only bytes added since the
/// last request are read; a research piece's own comment file is read for its id alone.
pub fn reply_counts(portal: &Portal, ids: &[&str]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    let (research, shared): (Vec<&str>, Vec<&str>) =
        ids.iter().partition(|id| id.starts_with("r:"));
    if !shared.is_empty() {
        counts.extend(shared_counts(portal, &shared));
    }
    if !research.is_empty() {
        counts.extend(threads::counts(portal, &research));
    }
    counts
}

#[derive(Default)]
struct Shared {
    file: Option<PathBuf>,
    offset: u64,
    carry: Vec<u8>,
    counts: BTreeMap<String, usize>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared {
    file: None,
    offset: 0,
    carry: Vec::new(),
    counts: BTreeMap::new(),
});

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn shared_counts(portal: &Portal, ids: &[&str]) -> BTreeMap<String, usize> {
    let file = portal.store.join("replies.jsonl");
    let mut cache = shared();
    if cache.file.as_deref() != Some(file.as_path()) {
        *cache = Shared {
            file: Some(file.clone()),
            ..Shared::default()
        };
    }
    let len = match std::fs::metadata(&file) {
        Ok(meta) => meta.len(),
        Err(_) => {
            cache.offset = 0;
            cache.carry.clear();
            cache.counts.clear();
            return BTreeMap::new();
        }
    };
    if len < cache.offset {
        cache.offset = 0;
        cache.carry.clear();
        cache.counts.clear();
    }
    if len > cache.offset
        && let Ok(mut open) = File::open(&file)
        && open.seek(SeekFrom::Start(cache.offset)).is_ok()
    {
        let mut bytes = Vec::new();
        if open.read_to_end(&mut bytes).is_ok() {
            cache.offset += bytes.len() as u64;
            let mut text = std::mem::take(&mut cache.carry);
            text.extend_from_slice(&bytes);
            let mut parts = text.split(|byte| *byte == b'\n').peekable();
            while let Some(line) = parts.next() {
                if parts.peek().is_none() {
                    cache.carry = line.to_vec();
                    break;
                }
                if line.is_empty() {
                    continue;
                }
                if let Ok(value) = serde_json::from_slice::<Value>(line)
                    && let Some(post) = value
                        .get("comment")
                        .and_then(|comment| comment.get("post"))
                        .and_then(Value::as_str)
                {
                    *cache.counts.entry(post.to_owned()).or_default() += 1;
                }
            }
        }
    }
    ids.iter()
        .filter_map(|id| {
            cache
                .counts
                .get(*id)
                .map(|count| ((*id).to_owned(), *count))
        })
        .collect()
}
