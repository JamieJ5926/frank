//! The memory store: one JSONL file, read on every call. An add appends under a lock; edits,
//! removals, consolidation and a pass that updates or forgets rewrite the file atomically.
//!
//! Donor: old Frank b134a953 `crates/frank_memory/src/store.rs`.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str;
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    FILE_NAME, IMPORTANCE_DEFAULT, IMPORTANCE_MAX, IMPORTANCE_MIN, Kind, MemoryEntry, Scope,
    now_secs,
};
use frank_fs::durable_write::durable_write;

/// One change the reconcile pass asks for. Donor: a reference harness's `memories/consolidation.md`, reshaped
/// from a whole-document rewrite into per-entry operations so an unrelated entry is never lost.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum Op {
    /// A new entry.
    Add {
        text: String,
        #[serde(default)]
        kind: Kind,
        #[serde(default)]
        scope: Scope,
        #[serde(default)]
        importance: Option<u8>,
    },
    /// Replacement text or importance for an entry that is still true.
    Update {
        id: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        importance: Option<u8>,
    },
    /// An entry a newer fact makes wrong: a superseded decision, a corrected path.
    Forget { id: String },
}

/// What one save did. A save whose text is near-identical to an existing note merges into that
/// note in place instead of adding a second row for the same fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saved {
    /// A new entry was appended.
    Added,
    /// An existing entry was updated, keeping its id.
    MergedExisting,
    /// An entry already held this kind and text, so nothing was written.
    Unchanged,
}

/// What one `apply_ops` changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Applied {
    pub added: usize,
    pub updated: usize,
    pub forgotten: usize,
}

impl Applied {
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }
}

#[derive(Debug)]
pub struct MemoryStore {
    dir: PathBuf,
    file: PathBuf,
}

impl MemoryStore {
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            file: dir.join(FILE_NAME),
        }
    }

    /// The directory holding the store file. Reading never creates it.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Every entry the file holds, in file order.
    pub fn entries(&self) -> Result<Vec<MemoryEntry>> {
        parse(&read(&self.file)?, &self.file)
    }

    /// Stores `text` under `kind`, tagged with `project` and `importance`. Storing the same kind
    /// and text again changes nothing and returns the entry that already holds that pair. A text
    /// that is near-identical to an existing note (overlap of at least `dedupe_overlap`, counting
    /// only words of more than two characters) updates that note in place, keeping its id, instead
    /// of adding one; `dedupe_overlap` of `0` turns the near-identical check off. Short words and
    /// numbers never raise the overlap, they only keep two notes apart: a word with a digit that
    /// only one of them has, or a short word swapped for another. A near-identical text never
    /// updates a note whose id is in `keep`: a batch passes the ids it has already saved, so one
    /// item cannot overwrite another.
    pub fn remember(
        &self,
        kind: Kind,
        text: &str,
        project: Option<&str>,
        dedupe_overlap: f32,
        keep: &[String],
    ) -> Result<(MemoryEntry, Saved)> {
        self.push(
            MemoryEntry {
                id: String::new(),
                kind,
                text: text.to_owned(),
                time: 0,
                scope: Scope::Project,
                project: project.map(str::to_owned),
                importance: IMPORTANCE_DEFAULT,
            },
            dedupe_overlap,
            keep,
        )
    }

    fn push(
        &self,
        mut entry: MemoryEntry,
        dedupe_overlap: f32,
        keep: &[String],
    ) -> Result<(MemoryEntry, Saved)> {
        let text = entry.text.trim();
        ensure!(!text.is_empty(), "memory text is empty");
        entry.text = text.to_owned();
        entry.importance = entry.importance.clamp(IMPORTANCE_MIN, IMPORTANCE_MAX);
        let _lock = lock_store(&self.file)?;
        let bytes = read(&self.file)?;
        let entries = parse(&bytes, &self.file)?;
        if let Some(hit) = entries.iter().find(|e| {
            e.kind == entry.kind
                && e.text == entry.text
                && e.scope == entry.scope
                && e.project == entry.project
        }) {
            return Ok((hit.clone(), Saved::Unchanged));
        }
        if dedupe_overlap > 0.0
            && let Some(index) = near_hit(
                &entries,
                &entry.text,
                entry.scope,
                entry.project.as_deref(),
                dedupe_overlap,
                keep,
            )
        {
            let mut updated = entries[index].clone();
            updated.text = entry.text;
            updated.kind = entry.kind;
            updated.time = now_secs();
            append_entries(&self.file, &bytes, [&updated])?;
            return Ok((updated, Saved::MergedExisting));
        }
        let entry = MemoryEntry {
            id: uuid::Uuid::new_v4().to_string(),
            time: now_secs(),
            ..entry
        };
        append_entries(&self.file, &bytes, [&entry])?;
        Ok((entry, Saved::Added))
    }

    /// Entries whose text holds `keyword`, ignoring case, newest first. An empty keyword lists the
    /// newest entries.
    pub fn recall(&self, keyword: &str, limit: usize) -> Result<Vec<MemoryEntry>> {
        let entries = self.entries()?;
        let needle: String = keyword
            .trim()
            .chars()
            .flat_map(char::to_lowercase)
            .collect();
        let mut lower = String::new();
        Ok(entries
            .into_iter()
            .rev()
            .filter(|e| {
                needle.is_empty() || {
                    lower.clear();
                    lower.extend(e.text.chars().flat_map(char::to_lowercase));
                    lower.contains(&needle)
                }
            })
            .take(limit)
            .collect())
    }

    /// Replaces one entry's text, or removes it. Returns false when no entry has `id`.
    pub fn edit(&self, id: &str, content: Option<&str>, remove: bool) -> Result<bool> {
        let _lock = lock_store(&self.file)?;
        let mut entries = parse(&read(&self.file)?, &self.file)?;
        let Some(index) = entries.iter().position(|entry| entry.id == id) else {
            return Ok(false);
        };
        if remove {
            entries.remove(index);
        } else if let Some(content) = content {
            ensure!(!content.trim().is_empty(), "memory text is empty");
            entries[index].text = content.trim().to_owned();
            entries[index].time = now_secs();
        }
        write_all(&self.file, &entries)?;
        Ok(true)
    }

    /// Applies `ops` under one lock. A batch that only adds appends in one write: an error rolls
    /// the append back, and a crash mid-write can leave a prefix of its lines. Any other batch is
    /// one atomic rewrite, so an updated entry keeps its position.
    pub fn apply(
        &self,
        ops: Vec<Op>,
        project: Option<&str>,
        dedupe_overlap: f32,
    ) -> Result<Applied> {
        if ops.is_empty() {
            return Ok(Applied::default());
        }
        let _lock = lock_store(&self.file)?;
        let result = (|| -> Result<Applied> {
            let pre_id = file_id(&self.file);
            let (bytes, mut entries) = match cached_entries(&self.file, pre_id) {
                Some(entries) => (read(&self.file)?, entries),
                None => {
                    let bytes = read(&self.file)?;
                    let entries = parse(&bytes, &self.file)?;
                    if pre_id.is_some() && file_id(&self.file) == pre_id {
                        record_parsed(&self.file, pre_id, &entries);
                    } else {
                        record_parsed(&self.file, None, &[]);
                    }
                    (bytes, entries)
                }
            };
            let before = entries.len();
            let applied = apply_ops(&mut entries, ops, project, dedupe_overlap);
            let post_id = if !applied.is_empty() {
                if applied.updated == 0 && applied.forgotten == 0 {
                    append_entries(&self.file, &bytes, &entries[before..])?;
                } else {
                    write_all(&self.file, &entries)?;
                }
                file_id(&self.file)
            } else if file_id(&self.file) == pre_id {
                pre_id
            } else {
                None
            };
            record_validated(&self.file, file_id(&self.file), entries.len());
            record_parsed(&self.file, post_id, &entries);
            Ok(applied)
        })();
        if result.is_err() {
            record_parsed(&self.file, None, &[]);
        }
        result
    }

    /// Merges duplicate entries: two entries whose texts normalize alike become one, keeping the
    /// newer text and the higher importance. Returns how many entries were removed.
    pub fn consolidate(&self) -> Result<usize> {
        let _lock = lock_store(&self.file)?;
        let entries = parse(&read(&self.file)?, &self.file)?;
        let before = entries.len();
        let merged = dedupe(entries);
        if merged.len() == before {
            return Ok(0);
        }
        write_all(&self.file, &merged)?;
        Ok(before - merged.len())
    }

    /// Runs the count and schedule checks in front of consolidation, and the merge itself, under
    /// one lock so the due decision, the stamp and the merge cannot interleave with another pass:
    /// a store that has grown by more than `after` entries since the last merge is merged, and so
    /// is one whose last run is `hours` old. Returns the entries removed, 0 when neither check fired.
    /// The file is not read when it is unchanged since this process last parsed it and neither
    /// check fires for the entry count it held then.
    pub fn consolidate_if_due(&self, after: usize, hours: u64) -> Result<usize> {
        let _lock = lock_store(&self.file)?;
        let id = file_id(&self.file);
        let now = now_secs();
        if let Some(count) = id.and_then(|id| validated_count(&self.file, id))
            && (count == 0 || !is_due(read_stamp(self.dir()), count, after, hours, now))
        {
            return Ok(0);
        }
        let entries = parse(&read(&self.file)?, &self.file)?;
        if entries.is_empty() || !is_due(read_stamp(self.dir()), entries.len(), after, hours, now) {
            record_validated(&self.file, id, entries.len());
            return Ok(0);
        }
        let before = entries.len();
        // Stamp first: an unwritable stamp must stop the pass before the merge, or every run merges again.
        write_stamp(self.dir(), now, before)?;
        let merged = dedupe(entries);
        let removed = before - merged.len();
        if removed > 0 {
            write_all(&self.file, &merged)?;
            write_stamp(self.dir(), now, merged.len())?;
        }
        Ok(removed)
    }
}

/// What tells one version of the store file from another: device, inode, length, modification
/// time and change time, both times to the nanosecond.
type FileId = (u64, u64, u64, i64, i64, i64, i64);

/// The store file this process last parsed or wrote, its identity then and its folded entry
/// count. Other processes write the file, so the count holds only while the identity matches.
static VALIDATED: Mutex<Option<(PathBuf, FileId, usize)>> = Mutex::new(None);

/// Parsed entries of a store file, keyed by its exact path and identity at the read or write
/// that produced them. Only `apply` uses it; the cache mutex is never held across file IO.
static PARSED: Mutex<Option<(PathBuf, FileId, Vec<MemoryEntry>)>> = Mutex::new(None);

/// The identity of `file`; `None` when it is missing or cannot be read.
#[cfg(unix)]
fn file_id(file: &Path) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(file).ok()?;
    Some((
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ))
}

/// No identity off unix, so every check reads the file.
#[cfg(not(unix))]
fn file_id(_file: &Path) -> Option<FileId> {
    None
}

/// Records that `file`, at identity `id`, holds `count` entries; no identity clears the record.
fn record_validated(file: &Path, id: Option<FileId>, count: usize) {
    *VALIDATED.lock().unwrap_or_else(PoisonError::into_inner) =
        id.map(|id| (file.to_path_buf(), id, count));
}

/// The entry count recorded for `file` at identity `id`.
fn validated_count(file: &Path, id: FileId) -> Option<usize> {
    match &*VALIDATED.lock().unwrap_or_else(PoisonError::into_inner) {
        Some((path, seen, count)) if path == file && *seen == id => Some(*count),
        _ => None,
    }
}

/// The cached entries for `file` at identity `id`; a missing identity or any mismatch clears
/// the cache and returns `None`.
fn cached_entries(file: &Path, id: Option<FileId>) -> Option<Vec<MemoryEntry>> {
    let mut guard = PARSED.lock().unwrap_or_else(PoisonError::into_inner);
    match (id, guard.as_ref()) {
        (Some(id), Some((path, seen, entries))) if path == file && *seen == id => {
            Some(entries.clone())
        }
        _ => {
            *guard = None;
            None
        }
    }
}

/// Caches `entries` for `file` at identity `id`; `None` clears the cache.
fn record_parsed(file: &Path, id: Option<FileId>, entries: &[MemoryEntry]) {
    *PARSED.lock().unwrap_or_else(PoisonError::into_inner) =
        id.map(|id| (file.to_path_buf(), id, entries.to_vec()));
}

/// Whether a store of `count` entries is due for a merge: it has no readable stamp, it has grown
/// by more than `after` entries since the stamp, or the stamp is `hours` old.
fn is_due(stamp: Option<(u64, usize)>, count: usize, after: usize, hours: u64, now: u64) -> bool {
    stamp.is_none_or(|(last, kept)| {
        count > kept.saturating_add(after) || now.saturating_sub(last) >= hours.saturating_mul(3600)
    })
}

/// The stamp file recording when the consolidation check last fired and the entry count it left.
const STAMP: &str = "consolidated.stamp";

/// Reads `<secs> <kept>` from the stamp. A one-number stamp from an older build has `kept = 0`;
/// a missing or unparsable stamp is `None`.
fn read_stamp(dir: &Path) -> Option<(u64, usize)> {
    let text = fs::read_to_string(dir.join(STAMP)).ok()?;
    let mut fields = text.split_whitespace();
    let secs = fields.next()?.parse().ok()?;
    let kept = fields.next().and_then(|k| k.parse().ok()).unwrap_or(0);
    Some((secs, kept))
}

fn write_stamp(dir: &Path, secs: u64, kept: usize) -> Result<()> {
    fs::write(dir.join(STAMP), format!("{secs} {kept}")).context("writing the consolidation stamp")
}

/// The entry in `entries` nearest to `text`, when its content-token overlap (Jaccard) reaches
/// `threshold`. Only words of more than two characters are scored. Short words and numbers never
/// raise the score, they only rule a row out (see `tells_apart`).
/// Only entries in the save's own visibility bucket are candidates: same `scope` and
/// same `project` tag, so a merge can never move a fact into a scope or project it did not name
/// (the entry keeps its stamp and takes the new text). Ties go to the earliest entry, so the
/// oldest note of a fact keeps its id. An entry whose id is in `keep` is no candidate. The early skip is exact: the union is at least the save's
/// token count, so a row whose overlap over that count is below `threshold` cannot reach it. A
/// row's words are walked without building its key, and only a word whose bit is set in the
/// save's token mask is searched for; a row that passes the skip then builds its own word set.
fn near_hit(
    entries: &[MemoryEntry],
    text: &str,
    scope: Scope,
    project: Option<&str>,
    threshold: f32,
    keep: &[String],
) -> Option<usize> {
    let mut save = String::new();
    key_into(text, &mut save);
    let mut words: Vec<&str> = save.split_whitespace().collect();
    words.sort_unstable();
    words.dedup();
    let tokens: Vec<&str> = words.iter().copied().filter(|word| is_long(word)).collect();
    let mask = tokens.iter().fold(0, |mask, token| mask | word_bit(token));
    let mut word = String::new();
    let mut key = String::new();
    let mut matched = vec![false; tokens.len()];
    let mut best: Option<(usize, f32)> = None;
    for (index, entry) in entries.iter().enumerate() {
        if entry.scope != scope
            || entry.project.as_deref() != project
            || keep.contains(&entry.id)
        {
            continue;
        }
        matched.fill(false);
        let mut shared = 0;
        for_each_word(&entry.text, &mut word, |word| {
            if mask & word_bit(word) != 0
                && let Ok(at) = tokens.binary_search_by(|token| (*token).cmp(word))
                && !matched[at]
            {
                matched[at] = true;
                shared += 1;
            }
        });
        if (shared as f32 / tokens.len() as f32) < threshold {
            continue;
        }
        key_into(&entry.text, &mut key);
        let mut other: Vec<&str> = key.split_whitespace().collect();
        other.sort_unstable();
        other.dedup();
        let union = tokens.len() + other.iter().filter(|word| is_long(word)).count() - shared;
        if union == 0 {
            continue;
        }
        let score = shared as f32 / union as f32;
        if score >= threshold
            && best.is_none_or(|(_, top)| score > top)
            && !tells_apart(&words, &other)
        {
            best = Some((index, score));
        }
    }
    best.map(|(index, _)| index)
}

/// Whether a word is long enough to be scored: more than two characters.
fn is_long(word: &str) -> bool {
    word.chars().nth(2).is_some()
}

/// Whether two texts, given as their sorted deduped words, state different facts: a word holding
/// a digit is in only one of them, or each has a short word the other lacks. A short word added
/// on one side only does not count.
fn tells_apart(a: &[&str], b: &[&str]) -> bool {
    let (mut digit, mut short_a, mut short_b) = (false, false, false);
    for (from, to, short) in [(a, b, &mut short_a), (b, a, &mut short_b)] {
        for word in from {
            if to.binary_search(word).is_err() {
                digit |= word.contains(char::is_numeric);
                *short |= !is_long(word);
            }
        }
    }
    digit || (short_a && short_b)
}

/// The bit a non-empty word holds in a 64-bit mask, from its byte length, first and last byte.
fn word_bit(word: &str) -> u64 {
    let bytes = word.as_bytes();
    let hash = bytes.len() * 961 + usize::from(bytes[0]) * 31 + usize::from(bytes[bytes.len() - 1]);
    1 << (hash % 64)
}

/// Calls `f` with every word of more than two characters in the key of `text` (see `key_into`),
/// in order, building one word at a time in `buf`.
fn for_each_word(text: &str, buf: &mut String, mut f: impl FnMut(&str)) {
    fn end(buf: &mut String, f: &mut impl FnMut(&str)) {
        if buf.chars().nth(2).is_some() {
            f(buf);
        }
        buf.clear();
    }
    buf.clear();
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at].is_ascii_alphanumeric() {
            let start = at;
            while at < bytes.len() && bytes[at].is_ascii_alphanumeric() {
                at += 1;
            }
            let tail = buf.len();
            buf.push_str(&text[start..at]);
            buf[tail..].make_ascii_lowercase();
        } else if bytes[at].is_ascii() {
            end(buf, &mut f);
            at += 1;
        } else {
            let Some(ch) = text[at..].chars().next() else {
                break;
            };
            for lower in ch.to_lowercase() {
                if lower.is_alphanumeric() {
                    buf.push(lower);
                } else {
                    end(buf, &mut f);
                }
            }
            at += ch.len_utf8();
        }
    }
    end(buf, &mut f);
}

fn write_all(file: &Path, entries: &[MemoryEntry]) -> Result<()> {
    let mut bytes = Vec::new();
    for entry in entries {
        push_line(&mut bytes, entry)?;
    }
    durable_write(file, &bytes)
}

/// Applies `ops` to `entries`. A new entry is stamped with `project` and appended; an entry the
/// ops name but the store does not hold is skipped. A text that matches an entry already stored,
/// exactly or within `dedupe_overlap` token overlap, updates that entry in place instead.
pub fn apply_ops(
    entries: &mut Vec<MemoryEntry>,
    ops: Vec<Op>,
    project: Option<&str>,
    dedupe_overlap: f32,
) -> Applied {
    let mut applied = Applied::default();
    for op in ops {
        match op {
            Op::Add {
                text,
                kind,
                scope,
                importance,
            } => {
                let text = text.trim();
                let stamped = match scope {
                    Scope::Project => project,
                    Scope::User => None,
                };
                if text.is_empty()
                    || entries.iter().any(|e| {
                        e.kind == kind
                            && e.text == text
                            && e.scope == scope
                            && e.project.as_deref() == stamped
                    })
                {
                    continue;
                }
                if dedupe_overlap > 0.0
                    && let Some(index) = near_hit(entries, text, scope, stamped, dedupe_overlap, &[])
                {
                    entries[index].text = text.to_owned();
                    entries[index].kind = kind;
                    entries[index].time = now_secs();
                    applied.updated += 1;
                    continue;
                }
                entries.push(MemoryEntry {
                    id: uuid::Uuid::new_v4().to_string(),
                    kind,
                    text: text.to_owned(),
                    time: now_secs(),
                    scope,
                    project: match scope {
                        Scope::Project => project.map(str::to_owned),
                        Scope::User => None,
                    },
                    importance: importance
                        .unwrap_or(IMPORTANCE_DEFAULT)
                        .clamp(IMPORTANCE_MIN, IMPORTANCE_MAX),
                });
                applied.added += 1;
            }
            Op::Update {
                id,
                text,
                importance,
            } => {
                let Some(entry) = entries.iter_mut().find(|e| e.id == id) else {
                    continue;
                };
                match text.map(|text| text.trim().to_owned()) {
                    Some(text) if !text.is_empty() => entry.text = text,
                    Some(_) => continue,
                    None => {}
                }
                if let Some(importance) = importance {
                    entry.importance = importance.clamp(IMPORTANCE_MIN, IMPORTANCE_MAX);
                }
                entry.time = now_secs();
                applied.updated += 1;
            }
            Op::Forget { id } => {
                let before = entries.len();
                entries.retain(|e| e.id != id);
                if entries.len() != before {
                    applied.forgotten += 1;
                }
            }
        }
    }
    applied
}

/// The key two entries merge under: their text lowercased, with every run of punctuation and
/// whitespace folded to one space.
fn key(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    key_into(text, &mut out);
    out
}

/// Writes the key of `text` into `out`, replacing its contents. ASCII takes a direct path; other
/// characters go through `char::to_lowercase`, so an expansion such as U+0130 can yield a separator.
fn key_into(text: &str, out: &mut String) {
    out.clear();
    let mut space = false;
    for ch in text.chars() {
        if ch.is_ascii() {
            push_key_char(
                out,
                &mut space,
                ch.is_ascii_alphanumeric(),
                ch.to_ascii_lowercase(),
            );
        } else {
            for lower in ch.to_lowercase() {
                push_key_char(out, &mut space, lower.is_alphanumeric(), lower);
            }
        }
    }
    out.truncate(out.trim_end().len());
}

fn push_key_char(out: &mut String, space: &mut bool, alphanumeric: bool, ch: char) {
    if alphanumeric {
        out.push(ch);
        *space = false;
    } else if !*space && !out.is_empty() {
        out.push(' ');
        *space = true;
    }
}

/// One entry per normalized text within one visibility bucket: the same text saved for two
/// projects, or once for every project and once for one, stays two entries. The newest text wins,
/// the highest importance is kept, and the survivor takes the earliest position of its group.
fn dedupe(entries: Vec<MemoryEntry>) -> Vec<MemoryEntry> {
    type Group = (Scope, Option<String>, String);
    let mut kept: BTreeMap<Group, MemoryEntry> = BTreeMap::new();
    let mut order: Vec<Group> = Vec::new();
    for entry in entries {
        let group = (entry.scope, entry.project.clone(), key(&entry.text));
        match kept.get_mut(&group) {
            Some(existing) => {
                if (entry.time, entry.importance) > (existing.time, existing.importance) {
                    existing.text = entry.text;
                    existing.kind = entry.kind;
                    existing.time = entry.time;
                    existing.id = entry.id;
                }
                existing.importance = existing.importance.max(entry.importance);
            }
            None => {
                order.push(group.clone());
                kept.insert(group, entry);
            }
        }
    }
    order
        .into_iter()
        .filter_map(|key| kept.remove(&key))
        .collect()
}

/// An exclusive lock on `name` in `dir`, so two writers to one file never interleave.
pub(crate) fn lock_in(dir: &Path, name: &str) -> Result<File> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join(name);
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    lock.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(lock)
}

fn lock_store(file: &Path) -> Result<File> {
    let dir = file
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    lock_in(dir, "memory.lock")
}

/// The file's bytes. A missing file (or a missing directory) is empty.
fn read(file: &Path) -> Result<Vec<u8>> {
    match fs::read(file) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

fn parse(bytes: &[u8], file: &Path) -> Result<Vec<MemoryEntry>> {
    let complete = complete_len(bytes);
    let text = str::from_utf8(&bytes[..complete])
        .with_context(|| format!("{} is not UTF-8", file.display()))?;
    let mut entries = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let mut entry = serde_json::from_str::<MemoryEntry>(line)
            .with_context(|| format!("{}:{}: not a memory entry", file.display(), n + 1))?;
        if entry.id.is_empty() {
            entry.id = format!("{:x}", Sha256::digest(line.as_bytes()));
        }
        entries.push(entry);
    }
    Ok(fold_ids(entries))
}

/// One entry per id, the last line for an id winning: a near-duplicate save appends the updated
/// note with its old id instead of rewriting the file. Old stores (one line per id) come back
/// in file order unchanged.
fn fold_ids(entries: Vec<MemoryEntry>) -> Vec<MemoryEntry> {
    let unique = {
        let mut seen = HashSet::with_capacity(entries.len());
        entries.iter().all(|entry| seen.insert(entry.id.as_str()))
    };
    if unique {
        return entries;
    }
    let mut seen = HashSet::with_capacity(entries.len());
    let mut kept = Vec::with_capacity(entries.len());
    for entry in entries.into_iter().rev() {
        if seen.insert(entry.id.clone()) {
            kept.push(entry);
        }
    }
    kept.reverse();
    kept
}

/// Appends entries as JSONL lines in one write and flushes it, without rewriting the entries
/// already in the file. The caller holds the store lock. A trailing line without its newline is a
/// valid entry saved without one or a line torn by an interrupted append: the first gets its
/// newline before the new lines, the second is cut back to the last complete line.
fn append_entries<'a>(
    file: &Path,
    bytes: &[u8],
    entries: impl IntoIterator<Item = &'a MemoryEntry>,
) -> Result<()> {
    let kept = complete_len(bytes);
    let mut out = Vec::new();
    if kept > 0 && !bytes[..kept].ends_with(b"\n") {
        out.push(b'\n');
    }
    for entry in entries {
        push_line(&mut out, entry)?;
    }
    let created = !file.exists();
    let mut handle = OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
        .with_context(|| format!("opening {} to append", file.display()))?;
    let result = (|| -> io::Result<()> {
        if kept < bytes.len() {
            handle.set_len(kept as u64)?;
        }
        handle.write_all(&out)?;
        handle.sync_all()
    })();
    if result.is_err() {
        let _ = handle.set_len(kept as u64);
        let _ = handle.sync_all();
    }
    result.with_context(|| format!("appending to {}", file.display()))?;
    if created {
        let dir = file
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        sync_dir(dir)?;
    }
    Ok(())
}

/// The length of `bytes` that holds complete entries. A last line without its newline is kept
/// when it parses as a memory entry (a store written without a trailing newline) and dropped
/// when it does not (a line torn by an interrupted append).
fn complete_len(bytes: &[u8]) -> usize {
    if bytes.is_empty() || bytes.ends_with(b"\n") {
        return bytes.len();
    }
    let line_start = bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |index| index + 1);
    if serde_json::from_slice::<MemoryEntry>(&bytes[line_start..]).is_ok() {
        bytes.len()
    } else {
        line_start
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)
        .and_then(|directory| directory.sync_all())
        .with_context(|| format!("flushing {}", dir.display()))
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<()> {
    Ok(())
}

fn push_line(bytes: &mut Vec<u8>, entry: &MemoryEntry) -> Result<()> {
    if bytes.last().is_some_and(|b| *b != b'\n') {
        bytes.push(b'\n');
    }
    serde_json::to_writer(&mut *bytes, entry)?;
    bytes.push(b'\n');
    Ok(())
}
