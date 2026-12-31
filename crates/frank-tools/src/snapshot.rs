//! Whole-file snapshot tags and the file-backed provenance store behind them, plus the `snapshot`
//! tool that lists, diffs and restores recorded versions.
//!
//! Source: earlier Frank crates/frank_tools/src/snapshot.rs at b134a9536, lines 1-306, with these
//! behaviours lifted:
//! - `read.snapshotMaxBytes` (4 MiB), donor lines 18-20. `record` refuses a larger text.
//!   `record_read` returns `None` for it, as donor lib.rs lines 1513-1514 emit no header for it.
//! - Four retained versions per path, newest first, oldest dropped on insert: donor lines 22-24
//!   and 97-98.
//! - An identical (tag, text) version is not stored twice; its displayed lines merge into the
//!   record: donor lines 78-87. Changed from the donor: an unrestricted record does not clear a
//!   read's seen-line restriction, so a failed edit cannot widen what an anchored payload may touch.
//! - Tag: `normalize_for_hash` (BOM strip, CRLF and lone CR to LF), donor lines 143-152;
//!   `normalize_file_hash_text` (drop each run of `[ \t\r]` before a newline or end), donor lines
//!   154-174; `compute_file_hash` (low 16 bits of xxh32 seed 0, four uppercase hex digits), donor
//!   lines 176-182, exposed as `SnapshotStore::tag_of`.
//! - `canonical_key` (realpath, else parent realpath plus file name, else the path as given),
//!   donor lines 216-228.
//! - `xxh32`, donor lines 230-288.
//! - `check_seen`, the seen-line refusal of donor anchored.rs lines 445-470 (`validate_seen_lines`):
//!   no record means unrestricted, and a restricted record with no displayed lines denies all.
//! - `record_read`, the read-side record of donor lib.rs lines 1513-1518.
//!
//! Changed from donor: the store is on disk under `<scratch_dir>/snapshots/`, so a restore survives
//! a turn boundary, and the process keeps an index of what it wrote so `read` and `edit` do not
//! re-read it. Each canonical path has a directory named by the 16 lowercase hex FNV-1a of its
//! canonical path string. It holds `path` (the canonical path), `<seq:08>-<TAG>.txt` (one version,
//! stored as the exact text given; the next sequence number is the newest plus one), and
//! `seen.log` (an append-only log of the seen lines of each restricted version, keyed by version
//! stem, replayed when the process first touches the path). Nothing is synced: a crash loses at
//! most a log row, and the version then reads as unrestricted until its next read; a power loss can
//! leave a new version or path file empty or missing (`atomic_replace`). Tags are
//! computed from the normalized text, and restore writes the stored bytes back unchanged.
//!
//! Beside the path directories, `<session id>/<key>` records the content id and lines one session
//! last saw of a path ([`Known`]), for `unseen`. The versions cannot serve: they are shared
//! between sessions, evicted after four, and a post-write version would change what a tag-less
//! restore undoes.
//!
//! The store is bounded by a sweep on a thread of its own, started by the first version a process
//! records and again every [`SWEEP_EVERY`] records. It shares the spill files' three caps
//! ([`Caps`]) and removes a directory, one path's or one session's, only whole.
//!
//! `<session id>/turn/` holds what `/undo` needs ([`ChangeLog`]): for each file the session's last
//! file-changing turn edited or wrote, its bytes before the turn and after the turn's last change.
//! They are kept apart from the versions because those are evicted after four and hold nothing of a
//! `write`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_session::session::store::SessionManager;
use frank_types::{
    AssistantContent, JsonObject, Message, TextContent, Tool, UserContent, fnv1a_64,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::edit_diff::{generate_diff_string, generate_unified_patch, normalize_to_lf};
use crate::env::Env;
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::{format_size, truncate_head};
use frank_fs::durable_write::{atomic_replace, atomic_replace_private, durable_write};
use frank_fs::path_utils::resolve_to_cwd;
use frank_machine::host::bash_config::BashConfig;
use frank_sandbox::Sandbox;
use frank_settings::tool_tuning::ReadToolSettings;
use frank_tool_api::file_mutation_queue::{throw_if_cancelled, with_file_mutation_queue};
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("snapshot");

/// The record id of a host with no session (`frank mcp serve`): one per process, never reused.
static PROCESS_ID: LazyLock<String> = LazyLock::new(|| {
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!("process-{}-{started}", std::process::id())
});

/// The session whose reads and writes the store records; `None` for a host with no session, whose
/// record lasts as long as its process.
pub type Session = Option<Rc<RefCell<SessionManager>>>;

use frank_tool_api::api::{Card, ToolDefinition, ToolEntry};

pub const ENTRY: crate::env::Entry = ToolEntry {
    name: NAME,
    build,
    read_only: false,
    card: Card::NONE,
};

const SNAPSHOT_SNIPPET: &str = "List, diff and restore the file versions read has recorded";

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(SnapshotTool::new(
            env.cwd,
            env.limits,
            env.scratch_dir,
            env.text.common.aborted.clone(),
            env.sandbox,
            &env.config.tools.read,
            &env.config.bash,
            crate::env::refuser(env.host),
            env.host.services.session.clone(),
        )),
        prompt_snippet: Some(SNAPSHOT_SNIPPET),
    }))
}

const STORE_DIR: &str = "snapshots";
const PATH_FILE: &str = "path";
const SEEN_FILE: &str = "seen.log";
/// The directory of a session's [`ChangeLog`], inside its record directory, and the list in it.
const TURN_DIR: &str = "turn";
const TURN_FILE: &str = "changes.json";

/// What this process knows of every path directory it has touched, and the lock that serializes
/// every store operation. A record changes version files and the seen log as one unit, so concurrent
/// calls must not interleave. The disk is the durable copy; this index only saves re-reading it on
/// every `read` and `edit`, and a directory that fails mid-operation is dropped and reloaded.
static STORE: Mutex<BTreeMap<PathBuf, Dir>> = Mutex::new(BTreeMap::new());

/// Takes the store lock. A poisoned lock is recovered: a failed operation drops the directory it
/// was changing, so a panic in another thread leaves at worst a stale index entry that reloads.
fn lock_store() -> MutexGuard<'static, BTreeMap<PathBuf, Dir>> {
    STORE.lock().unwrap_or_else(PoisonError::into_inner)
}

const SWEEP_EVERY: u64 = 1000;

/// The start of the name a directory takes while the sweep deletes it.
const SWEPT: &str = ".swept-";

/// Whether a directory of the store is one a sweep is deleting.
fn is_swept(name: &std::ffi::OsStr) -> bool {
    name.as_encoded_bytes().starts_with(SWEPT.as_bytes())
}

/// Starts a sweep of `root` when one is due. Every record counts, so the caller never walks the
/// store itself. A one-shot process may exit before its sweep ends; what it renamed and did not
/// delete goes with the next sweep.
fn sweep_when_due(root: &Path, caps: Caps) {
    static RECORDS: AtomicU64 = AtomicU64::new(0);
    if !RECORDS
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(SWEEP_EVERY)
    {
        return;
    }
    let root = root.to_path_buf();
    // Best effort: with no thread to run it, the next due record tries again.
    let _ = std::thread::Builder::new()
        .name("frank-snapshot-sweep".to_owned())
        .spawn(move || sweep(&root, &caps));
}

/// `[bash] spillRetainSecs`, `spillProtectSecs` and `spillMaxTotalBytes`, which the snapshot store
/// shares with the spill files.
#[derive(Clone, Copy)]
struct Caps {
    retain: Duration,
    protect: Duration,
    max_total: u64,
}

impl From<&BashConfig> for Caps {
    fn from(bash: &BashConfig) -> Self {
        Self {
            retain: Duration::from_secs(bash.spill_retain_secs),
            protect: Duration::from_secs(bash.spill_protect_secs),
            max_total: bash.spill_max_total_bytes as u64,
        }
    }
}

/// One directory of the store as the sweep measured it.
struct Unit {
    dir: PathBuf,
    /// The directory's own mtime, which every record of a version moves.
    stamp: SystemTime,
    /// The newest mtime of the directory and its files.
    used: SystemTime,
    bytes: u64,
}

impl Unit {
    fn measure(dir: PathBuf) -> Option<Self> {
        let stamp = fs::symlink_metadata(&dir)
            .ok()
            .filter(|meta| meta.is_dir())?
            .modified()
            .ok()?;
        let (mut used, mut bytes) = (stamp, 0);
        for file in fs::read_dir(&dir).ok()?.flatten() {
            let meta = file.metadata().ok()?;
            used = used.max(meta.modified().ok()?);
            bytes += meta.len();
        }
        Some(Self {
            dir,
            stamp,
            used,
            bytes,
        })
    }

    /// Removes the directory unless it was used since it was measured. The rename is under the
    /// store lock, so no call of this process sees half a directory; the delete is outside it.
    fn remove(&self) -> bool {
        let Some(name) = self.dir.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        let gone = self
            .dir
            .with_file_name(format!("{SWEPT}{}-{name}", std::process::id()));
        {
            let mut cache = lock_store();
            let unused = fs::metadata(&self.dir)
                .and_then(|meta| meta.modified())
                .is_ok_and(|stamp| stamp == self.stamp);
            if !unused || fs::rename(&self.dir, &gone).is_err() {
                return false;
            }
            cache.remove(&self.dir);
        }
        // What stays is deleted by the next sweep.
        let _ = fs::remove_dir_all(&gone);
        true
    }
}

/// Removes what the caps no longer keep under `root`, least recently used first. A directory used
/// within `protect` always stays, since a running chat may restore it or anchor an edit on it.
/// Past that age it goes when it is older than `retain`, or while the store is over `max_total`.
/// Best effort: an entry that cannot be read or removed is skipped.
fn sweep(root: &Path, caps: &Caps) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut units = Vec::new();
    for entry in entries.flatten() {
        if is_swept(&entry.file_name()) {
            let _ = fs::remove_dir_all(entry.path());
        } else if let Some(unit) = Unit::measure(entry.path()) {
            units.push(unit);
        }
    }
    units.sort_by_key(|unit| unit.used);
    let mut total: u64 = units.iter().map(|unit| unit.bytes).sum();
    let now = SystemTime::now();
    for unit in units {
        let age = now.duration_since(unit.used).unwrap_or_default();
        if age < caps.protect || (age <= caps.retain && total <= caps.max_total) {
            break;
        }
        if unit.remove() {
            total -= unit.bytes;
        }
    }
}

const DESCRIPTION: &str = "Inspect and restore file versions recorded by read. list shows each recorded path and version, newest first; diff shows the unified diff from a recorded version to the current file; restore writes a recorded version back to the file. tag selects a version by its 4-hex content tag (default: newest).";

/// Seen lines per restricted version, keyed by version stem `<seq:08>-<TAG>`. An entry present
/// means the version restricts edits to those lines.
type Seen = BTreeMap<String, Lines>;

/// Line numbers as sorted, disjoint, non-adjacent inclusive ranges, so a read of a whole file is
/// one range rather than a number per line.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
struct Lines(Vec<(usize, usize)>);

impl Lines {
    fn from_numbers(numbers: &[usize]) -> Self {
        let sorted: Cow<[usize]> = if numbers.is_sorted() {
            Cow::Borrowed(numbers)
        } else {
            let mut copy = numbers.to_vec();
            copy.sort_unstable();
            Cow::Owned(copy)
        };
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for &number in sorted.iter() {
            match ranges.last_mut() {
                Some((_, end)) if number <= *end + 1 => *end = (*end).max(number),
                _ => ranges.push((number, number)),
            }
        }
        Self(ranges)
    }

    fn contains(&self, number: usize) -> bool {
        self.covers(number, number)
    }

    fn covers(&self, start: usize, end: usize) -> bool {
        let at = self.0.partition_point(|&(_, last)| last < start);
        self.0
            .get(at)
            .is_some_and(|&(first, last)| first <= start && end <= last)
    }

    /// The first range of `1..=last` not in the set.
    fn first_gap(&self, last: usize) -> Option<(usize, usize)> {
        let mut next = 1;
        for &(start, end) in &self.0 {
            if next > last {
                break;
            }
            if start > next {
                return Some((next, (start - 1).min(last)));
            }
            next = next.max(end + 1);
        }
        (next <= last).then_some((next, last))
    }

    /// Adds `other`'s lines. False when they were all there already.
    fn merge(&mut self, other: &Lines) -> bool {
        if other.0.iter().all(|&(start, end)| self.covers(start, end)) {
            return false;
        }
        let mut all: Vec<(usize, usize)> = self.0.iter().chain(&other.0).copied().collect();
        all.sort_unstable();
        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(all.len());
        for (start, end) in all {
            match merged.last_mut() {
                Some((_, last)) if start <= *last + 1 => *last = (*last).max(end),
                _ => merged.push((start, end)),
            }
        }
        self.0 = merged;
        true
    }
}

/// The content id and displayed lines one session last saw of one path, stored as JSON at
/// `<root>/<session id>/<key>`. The versions cannot serve: they are shared between sessions,
/// evicted after four, and a post-write version would change what a tag-less restore undoes.
/// The session directory has no `path` file, so `recorded_paths` skips it, and it ages out with
/// the same scratch sweep.
#[derive(Serialize, Deserialize)]
struct Known {
    id: u64,
    lines: Lines,
}

impl Known {
    /// The record at `file`. A missing or unreadable one reads as none.
    fn load(file: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(file).ok()?).ok()
    }

    fn save(&self, file: &Path) -> Result<()> {
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        atomic_replace(file, &serde_json::to_vec(self)?)?;
        Ok(())
    }
}

/// One stored version, as read back from a path directory.
pub struct Entry {
    pub tag: String,
    pub text: String,
}

/// A stored version. `id` fingerprints the stored text, so a repeat record of an identical text
/// is recognized without reading the stored copy.
struct Version {
    seq: u64,
    tag: String,
    id: u64,
}

impl Version {
    fn stem(&self) -> String {
        format!("{:08}-{}", self.seq, self.tag)
    }

    fn file(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.txt", self.stem()))
    }
}

/// The versions of one path, newest first, and the seen lines of its restricted versions.
struct Dir {
    versions: Vec<Version>,
    seen: Seen,
}

/// The store settings and the data a store task owns. Every field is `Send`, so a task moves a
/// clone onto a blocking thread while the session stays on the calling thread.
#[derive(Clone)]
struct Limits {
    root: PathBuf,
    max_bytes: usize,
    max_versions: usize,
    context_lines: usize,
    seen_rows: usize,
    caps: Caps,
}

impl Limits {
    /// Fails for a text over the snapshot size limit.
    fn check_size(&self, path: &Path, len: usize) -> Result<()> {
        if len > self.max_bytes {
            bail!(
                "{} is {} long; the snapshot limit is {}",
                path.display(),
                format_size(len),
                format_size(self.max_bytes)
            );
        }
        Ok(())
    }

    /// Records `text` as a version of `path` and returns its tag. `incoming` restricts the version
    /// to those seen lines.
    fn put(&self, path: &Path, text: &str, incoming: Option<&Lines>) -> Result<String> {
        let key = canonical_key(path);
        let dir = self.root.join(key_hex(&key));
        let mut cache = lock_store();
        let result = put_in(self, &mut cache, &dir, &key, text, incoming);
        if result.is_err() {
            cache.remove(&dir);
        } else {
            // After the record, so the sweep cannot take the directory this call is using.
            sweep_when_due(&self.root, self.caps);
        }
        result
    }

    /// Refuses `anchors` that the read which produced `tag` never displayed. A version with no
    /// seen-line record is unrestricted.
    fn check_seen(&self, path: &Path, tag: &str, anchors: &[usize]) -> Result<()> {
        let dir = self.root.join(key_hex(&canonical_key(path)));
        let mut cache = lock_store();
        let state = dir_state(&mut cache, &dir, self.seen_rows)?;
        let Some(version) = state.versions.iter().find(|version| version.tag == tag) else {
            return Ok(());
        };
        let Some(lines) = state.seen.get(&version.stem()) else {
            return Ok(());
        };
        let unseen: Vec<usize> = anchors
            .iter()
            .copied()
            .filter(|line| !lines.contains(*line))
            .collect();
        if unseen.is_empty() {
            return Ok(());
        }
        bail!(
            "{}: line(s) {unseen:?} were never displayed by the read that produced #{tag}. Re-read {} and anchor only on lines you have seen.",
            path.display(),
            path.display()
        )
    }
}

/// File-backed map from canonical path to its retained versions. The limits are the `read`
/// settings `read.snapshotMaxBytes`, `read.snapshotVersions`, `read.snapshotContextLines` and
/// `read.snapshotSeenRows`, and the `[bash]` caps the sweep keeps it under ([`Caps`]). Each method that touches files runs its work on a blocking thread
/// (`store_task`) and is awaited by its caller. The session is `Rc`, so the store is not `Send`.
#[derive(Clone)]
pub struct SnapshotStore {
    limits: Limits,
    session: Session,
}

impl SnapshotStore {
    pub fn new(
        scratch_dir: &Path,
        read: &ReadToolSettings,
        bash: &BashConfig,
        session: Session,
    ) -> Self {
        Self {
            session,
            limits: Limits {
                root: scratch_dir.join(STORE_DIR),
                max_bytes: read.snapshot_max_bytes,
                max_versions: read.snapshot_versions,
                context_lines: read.snapshot_context_lines,
                seen_rows: read.snapshot_seen_rows,
                caps: Caps::from(bash),
            },
        }
    }

    /// Records `text` as an unrestricted version and returns its tag. Fails for a text over
    /// the snapshot size limit.
    pub async fn record(&self, path: &Path, text: &str) -> Result<String> {
        self.limits.check_size(path, text.len())?;
        let limits = self.limits.clone();
        let (path, text) = (path.to_path_buf(), text.to_owned());
        store_task(move || limits.put(&path, &text, None)).await
    }

    /// Records `text` as a version restricted to the displayed `seen` lines and returns its tag.
    /// `None` when the text is over the snapshot size limit: nothing is recorded, as with donor
    /// lib.rs lines 1513-1514.
    pub async fn record_read(
        &self,
        path: &Path,
        text: &str,
        seen: &[usize],
    ) -> Result<Option<String>> {
        if text.len() > self.limits.max_bytes {
            return Ok(None);
        }
        let lines = Lines::from_numbers(seen);
        let known_dir = self.known_dir();
        let limits = self.limits.clone();
        let (path, text) = (path.to_path_buf(), text.to_owned());
        store_task(move || {
            let tag = limits.put(&path, &text, Some(&lines))?;
            note_read(&known_file(&known_dir, &path), &text, &lines)?;
            Ok(Some(tag))
        })
        .await
    }

    /// This session knows all of `text` as the content of `path`.
    pub async fn note_written(&self, path: &Path, text: &str) -> Result<()> {
        let known_dir = self.known_dir();
        let (path, text) = (path.to_path_buf(), text.to_owned());
        store_task(move || {
            let known = Known {
                id: content_id(&text),
                lines: Lines(vec![(1, text.lines().count().max(1))]),
            };
            let _lock = lock_store();
            known.save(&known_file(&known_dir, &path))
        })
        .await
    }

    /// The first inclusive 1-based line range of `text` this session has not seen as the content
    /// of `path`, `None` when it knows it whole. A failed store task is an error, not a range.
    pub async fn unseen(&self, path: &Path, text: &str) -> Result<Option<(usize, usize)>> {
        let known_dir = self.known_dir();
        let (path, text) = (path.to_path_buf(), text.to_owned());
        store_task(move || {
            let last = text.lines().count();
            if last == 0 {
                return Ok(None);
            }
            let id = content_id(&text);
            Ok(match Known::load(&known_file(&known_dir, &path)) {
                Some(known) if known.id == id => known.lines.first_gap(last),
                _ => Some((1, last)),
            })
        })
        .await
    }

    /// Refuses `anchors` that the read which produced `tag` never displayed. A version with no
    /// seen-line record is unrestricted.
    pub async fn check_seen(&self, path: &Path, tag: &str, anchors: &[usize]) -> Result<()> {
        let limits = self.limits.clone();
        let (path, tag, anchors) = (path.to_path_buf(), tag.to_owned(), anchors.to_vec());
        store_task(move || limits.check_seen(&path, &tag, &anchors)).await
    }

    /// The bash calls still in context that are one plain `cat` naming `target`, exited 0 and
    /// left their output in the transcript, newest first. The transcript holds what the model got,
    /// after truncation, the large-output gate, hooks and secret masking, so the caller proves a
    /// whole read by comparing that text with the files' bytes.
    pub fn cat_shown(&self, cwd: &Path, target: &Path) -> Result<Vec<CatShown>> {
        let Some(session) = &self.session else {
            return Ok(Vec::new());
        };
        let messages = session.borrow().build_session_context(None)?.messages;
        let target = canonical_key(target);
        let mut calls: &[AssistantContent] = &[];
        let mut shown = Vec::new();
        for message in &messages {
            let result = match message {
                Message::Assistant(assistant) => {
                    calls = &assistant.content;
                    continue;
                }
                Message::ToolResult(result) => result,
                _ => continue,
            };
            let exit_code = result.details.as_ref().and_then(|d| d.get("exitCode"));
            if result.tool_name != "bash"
                || result.is_error
                || exit_code.and_then(Value::as_i64) != Some(0)
            {
                continue;
            }
            let [UserContent::Text(text)] = result.content.as_slice() else {
                continue;
            };
            let Some(call) = calls.iter().find_map(|content| match content {
                AssistantContent::ToolCall(call) if call.id == result.tool_call_id => Some(call),
                _ => None,
            }) else {
                continue;
            };
            let command = call.arguments.get("command").and_then(Value::as_str);
            let Some(words) = command.and_then(cat_words) else {
                continue;
            };
            let base = match call.arguments.get("cwd").and_then(Value::as_str) {
                Some(dir) => resolve_to_cwd(dir, cwd)?,
                None => cwd.to_path_buf(),
            };
            let paths: Vec<PathBuf> = words.iter().map(|word| base.join(word)).collect();
            if paths.iter().any(|path| canonical_key(path) == target) {
                shown.push(CatShown {
                    paths,
                    text: text.text.clone(),
                });
            }
        }
        shown.reverse();
        Ok(shown)
    }

    /// The directory of this session's records. It is resolved here, on the calling thread, where
    /// the session is; the session borrow ends before any IO.
    fn known_dir(&self) -> PathBuf {
        match &self.session {
            Some(session) => self.limits.root.join(&session.borrow().header().id),
            None => self.limits.root.join(PROCESS_ID.as_str()),
        }
    }

    /// Newest version as `(tag, text)`. An unreadable store reads as empty.
    pub fn latest(&self, path: &Path) -> Option<(String, String)> {
        let mut newest = None;
        self.walk(path, |index, entry| {
            if index == 0 {
                newest = Some(entry);
            }
        })
        .ok()?;
        newest.map(|entry| (entry.tag, entry.text))
    }

    /// Text of the newest version whose tag is `tag`. An unreadable store reads as empty.
    pub fn get(&self, path: &Path, tag: &str) -> Option<String> {
        let mut found = None;
        self.walk(path, |_, entry| {
            if found.is_none() && entry.tag == tag {
                found = Some(entry);
            }
        })
        .ok()?;
        found.map(|entry| entry.text)
    }

    /// Every retained version of `path` with its text, newest first.
    pub fn entries(&self, path: &Path) -> Result<Vec<Entry>> {
        let mut all = Vec::new();
        self.walk(path, |_, entry| all.push(entry))?;
        Ok(all)
    }

    /// Visits each retained version of `path` newest first, reading one version's text at a
    /// time so that only the entry `visit` keeps stays alive. Any unreadable version fails the
    /// whole walk, as `entries` always has.
    fn walk(&self, path: &Path, mut visit: impl FnMut(usize, Entry)) -> Result<()> {
        let dir = self.dir_of(path);
        let mut cache = lock_store();
        let state = dir_state(&mut cache, &dir, self.limits.seen_rows)?;
        for (index, version) in state.versions.iter().enumerate() {
            let file = version.file(&dir);
            let text = fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            visit(
                index,
                Entry {
                    tag: version.tag.clone(),
                    text,
                },
            );
        }
        Ok(())
    }

    /// Canonical paths that have at least one recorded version. An unreadable store reads as empty.
    pub fn recorded_paths(&self) -> Vec<PathBuf> {
        let Ok(read) = fs::read_dir(&self.limits.root) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = read
            .filter_map(|entry| entry.ok())
            .filter(|entry| !is_swept(&entry.file_name()))
            .filter_map(|entry| fs::read_to_string(entry.path().join(PATH_FILE)).ok())
            .map(PathBuf::from)
            .collect();
        paths.sort();
        paths
    }

    /// Content tag of `text`: the low 16 bits of xxh32 (seed 0) over the normalized text, as four
    /// uppercase hex digits.
    pub fn tag_of(text: &str) -> String {
        fingerprint(text).0
    }

    fn dir_of(&self, path: &Path) -> PathBuf {
        self.limits.root.join(key_hex(&canonical_key(path)))
    }
}

/// Runs `work` on a blocking thread through `blocking`, so its file IO and hashing stay off the
/// loop thread. The token is never cancelled, so the write always finishes and per-session write
/// order holds; errors from `work` pass through unlabelled.
async fn store_task<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    blocking(&CancellationToken::new(), "", work).await
}

/// The record of what one session saw of `path`, in that session's `known_dir`.
fn known_file(known_dir: &Path, path: &Path) -> PathBuf {
    known_dir.join(key_hex(&canonical_key(path)))
}

/// Adds the displayed `lines` of `text` to the session record at `file`.
fn note_read(file: &Path, text: &str, lines: &Lines) -> Result<()> {
    let id = content_id(text);
    let _lock = lock_store();
    let known = match Known::load(file) {
        Some(mut known) if known.id == id => {
            if !known.lines.merge(lines) {
                return Ok(());
            }
            known
        }
        _ => Known {
            id,
            lines: lines.clone(),
        },
    };
    known.save(file)
}

/// Records one version in `dir` and returns its tag. Disk changes come first and the index follows,
/// so an error leaves the caller to drop the index entry.
fn put_in(
    limits: &Limits,
    cache: &mut BTreeMap<PathBuf, Dir>,
    dir: &Path,
    key: &str,
    text: &str,
    incoming: Option<&Lines>,
) -> Result<String> {
    let (tag, id) = fingerprint(text);
    let state = dir_state(cache, dir, limits.seen_rows)?;
    let mut changed: Vec<String> = Vec::new();
    match state
        .versions
        .iter()
        .position(|version| version.tag == tag && version.id == id)
    {
        // Recorded again while newest: nothing moves. A version a read restricted keeps that
        // restriction, and a later full-file record does not widen it.
        Some(0) => {
            let stem = state.versions[0].stem();
            if let (Some(lines), Some(set)) = (incoming, state.seen.get_mut(&stem))
                && set.merge(lines)
            {
                changed.push(stem);
            }
        }
        // Recorded again: the same version becomes the newest, so `list`, a tag-less restore
        // and the eviction order all see it as the version just recorded.
        Some(index) => {
            let mut version = state.versions.remove(index);
            let old_stem = version.stem();
            let old_file = version.file(dir);
            version.seq = state.versions.first().map_or(1, |newest| newest.seq + 1);
            let moved = version.file(dir);
            fs::rename(&old_file, &moved)
                .with_context(|| format!("renaming {}", old_file.display()))?;
            let new_stem = version.stem();
            if let Some(mut set) = state.seen.remove(&old_stem) {
                if let Some(lines) = incoming {
                    set.merge(lines);
                }
                state.seen.insert(new_stem.clone(), set);
                changed.push(new_stem);
            }
            changed.push(old_stem);
            state.versions.insert(0, version);
        }
        None => {
            if state.versions.is_empty() {
                fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
                atomic_replace(&dir.join(PATH_FILE), key.as_bytes())?;
            }
            let version = Version {
                seq: state.versions.first().map_or(1, |newest| newest.seq + 1),
                tag: tag.to_owned(),
                id,
            };
            atomic_replace(&version.file(dir), text.as_bytes())?;
            if let Some(lines) = incoming {
                let stem = version.stem();
                state.seen.insert(stem.clone(), lines.clone());
                changed.push(stem);
            }
            state.versions.insert(0, version);
            for dropped in state
                .versions
                .split_off(limits.max_versions.min(state.versions.len()))
            {
                let file = dropped.file(dir);
                fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
                let stem = dropped.stem();
                if state.seen.remove(&stem).is_some() {
                    changed.push(stem);
                }
            }
        }
    }
    append_seen(dir, &state.seen, &changed)?;
    // Every record is a use. The stamp comes after the rows are written, so a stamp fault cannot
    // drop a row.
    stamp_use(dir)?;
    Ok(tag)
}

/// The index of `dir`, loaded from disk the first time this process touches it. A directory that
/// has vanished since is loaded again.
fn dir_state<'a>(
    cache: &'a mut BTreeMap<PathBuf, Dir>,
    dir: &Path,
    seen_rows: usize,
) -> Result<&'a mut Dir> {
    if cache
        .get(dir)
        .is_some_and(|state| !state.versions.is_empty() && !dir.is_dir())
    {
        cache.remove(dir);
    }
    if !cache.contains_key(dir) {
        cache.insert(dir.to_path_buf(), load_dir(dir, seen_rows)?);
    }
    Ok(cache.get_mut(dir).expect("inserted above"))
}

fn load_dir(dir: &Path, seen_rows: usize) -> Result<Dir> {
    let versions = scan(dir)?;
    let seen = load_seen(dir, &versions, seen_rows)?;
    Ok(Dir { versions, seen })
}

/// Stored versions in `dir`, newest first. A missing directory holds none.
fn scan(dir: &Path) -> Result<Vec<Version>> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    let mut versions = Vec::new();
    for entry in read {
        let file = entry
            .with_context(|| format!("reading {}", dir.display()))?
            .path();
        let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((seq, tag)) = name
            .strip_suffix(".txt")
            .and_then(|stem| stem.split_once('-'))
        else {
            continue;
        };
        let Ok(seq) = seq.parse::<u64>() else {
            continue;
        };
        let text =
            fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        versions.push(Version {
            seq,
            tag: tag.to_owned(),
            id: fingerprint(&text).1,
        });
    }
    versions.sort_by_key(|version| std::cmp::Reverse(version.seq));
    Ok(versions)
}

/// Replays the seen log: one JSON row `[stem, lines]` per change, `null` lines dropping the stem.
/// An unreadable row (a torn last write) is skipped, so the worst loss is a version reading as
/// unrestricted, which a re-read restores. A log grown past `seen_rows` (`read.snapshotSeenRows`)
/// is rewritten.
fn load_seen(dir: &Path, versions: &[Version], seen_rows: usize) -> Result<Seen> {
    let file = dir.join(SEEN_FILE);
    let mut reader = match fs::File::open(&file) {
        Ok(handle) => BufReader::new(handle),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Seen::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", file.display())),
    };
    let mut seen = Seen::new();
    let mut rows = 0usize;
    let mut line = Vec::new();
    while reader
        .read_until(b'\n', &mut line)
        .with_context(|| format!("reading {}", file.display()))?
        > 0
    {
        if let Ok((stem, lines)) =
            serde_json::from_str::<(String, Option<Lines>)>(&String::from_utf8_lossy(&line))
        {
            rows += 1;
            match lines {
                Some(lines) => seen.insert(stem, lines),
                None => seen.remove(&stem),
            };
        }
        line.clear();
    }
    let live: BTreeSet<String> = versions.iter().map(Version::stem).collect();
    seen.retain(|stem, _| live.contains(stem));
    if rows > seen_rows {
        let all: Vec<String> = seen.keys().cloned().collect();
        let mut text = String::new();
        push_rows(&mut text, &seen, &all)?;
        durable_write(&file, text.as_bytes())?;
    }
    Ok(seen)
}

/// Moves the mtime of the path dir to now. The scratch sweep (tools/scratch.sh
/// sweep_agent_scratch) judges a dir by its newest mtime, and a record that adds nothing writes
/// nothing, so a read or edit of an unchanged file would age out while in use.
fn stamp_use(dir: &Path) -> Result<()> {
    fs::File::open(dir)
        .and_then(|handle| handle.set_modified(SystemTime::now()))
        .with_context(|| format!("stamping {}", dir.display()))
}

/// Appends the current state of each `changed` stem to the seen log with one write and no sync.
/// A leading newline ends any torn row a crash left behind.
fn append_seen(dir: &Path, seen: &Seen, changed: &[String]) -> Result<()> {
    if changed.is_empty() {
        return Ok(());
    }
    let mut text = String::from("\n");
    push_rows(&mut text, seen, changed)?;
    let file = dir.join(SEEN_FILE);
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .with_context(|| format!("opening {}", file.display()))?;
    log.write_all(text.as_bytes())
        .with_context(|| format!("writing {}", file.display()))
}

fn push_rows(text: &mut String, seen: &Seen, stems: &[String]) -> Result<()> {
    for stem in stems {
        text.push_str(&serde_json::to_string(&(stem, seen.get(stem)))?);
        text.push('\n');
    }
    Ok(())
}

/// Tag and content id of `text`. The tag is the low 16 bits of xxh32 (seed 0) over the normalized
/// text, as four uppercase hex digits. The id is xxh32 seeds 0 and 1 over the raw text, which with
/// the tag tells two stored texts apart without comparing them.
fn fingerprint(text: &str) -> (String, u64) {
    let normalized = normalized_for_tag(text);
    let tagged = xxh32(normalized.as_bytes(), 0);
    let raw_seed0 = match &normalized {
        Cow::Borrowed(body) if body.len() == text.len() => tagged,
        _ => xxh32(text.as_bytes(), 0),
    };
    (format!("{:04X}", tagged & 0xffff), join_id(raw_seed0, text))
}

/// The content id of `text`, as `fingerprint` returns it, without computing the tag.
fn content_id(text: &str) -> u64 {
    join_id(xxh32(text.as_bytes(), 0), text)
}

/// The content id from the seed 0 hash of the raw `text` and its seed 1 hash.
fn join_id(raw_seed0: u32, text: &str) -> u64 {
    u64::from(raw_seed0) << 32 | u64::from(xxh32(text.as_bytes(), 1))
}

/// The text the tag is computed from. Text with no BOM, CR or trailing blanks is its own
/// normalization and is borrowed, so the common case copies nothing.
fn normalized_for_tag(text: &str) -> Cow<'_, str> {
    let body = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    if is_normalized(body) {
        return Cow::Borrowed(body);
    }
    Cow::Owned(remove_trailing_runs(&normalize_for_hash(text)))
}

/// True when `remove_trailing_runs(normalize_for_hash(text))` would return `text` unchanged: no CR
/// and no blank before a newline or the end.
fn is_normalized(text: &str) -> bool {
    !text.contains('\r')
        && !text.contains(" \n")
        && !text.contains("\t\n")
        && !text.ends_with([' ', '\t'])
}

/// One plain `cat` call: the files it named, in order, and the output the transcript holds.
pub struct CatShown {
    pub paths: Vec<PathBuf>,
    pub text: String,
}

/// The file words of a command that is exactly `cat <literal path>...`. Anything the shell would
/// expand or treat as syntax, and any flag, is `None`.
fn cat_words(command: &str) -> Option<Vec<&str>> {
    let mut words = command
        .trim_matches([' ', '\t', '\n'])
        .split([' ', '\t'])
        .filter(|word| !word.is_empty());
    if words.next()? != "cat" {
        return None;
    }
    let literal = |word: &str| {
        !word.starts_with('-')
            && word
                .chars()
                .all(|c| c.is_alphanumeric() || "_-./+,@%:=".contains(c))
    };
    let paths: Vec<&str> = words.collect();
    (!paths.is_empty() && paths.iter().all(|word| literal(word))).then_some(paths)
}

/// Directory name for a canonical path: 16 lowercase hex digits of its FNV-1a 64 hash.
fn key_hex(canonical: &str) -> String {
    format!("{:016x}", fnv1a_64(canonical.as_bytes()))
}

/// Canonical key for a path: realpath, else parent realpath plus file name, else the path as given.
fn canonical_key(path: &Path) -> String {
    if let Ok(canonical) = fs::canonicalize(path) {
        return canonical.to_string_lossy().into_owned();
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(parent) = fs::canonicalize(parent)
    {
        return parent.join(name).to_string_lossy().into_owned();
    }
    path.to_string_lossy().into_owned()
}

/// Strips a UTF-8 BOM and normalizes every line ending to LF.
fn normalize_for_hash(raw: &str) -> String {
    let without_bom = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    if without_bom.contains('\r') {
        without_bom.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        without_bom.to_string()
    }
}

/// Removes each run of `[ \t\r]` that precedes a newline or end of input.
fn remove_trailing_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for ch in text.chars() {
        match ch {
            ' ' | '\t' | '\r' => run.push(ch),
            '\n' => {
                run.clear();
                out.push('\n');
            }
            other => {
                out.push_str(&run);
                run.clear();
                out.push(other);
            }
        }
    }
    // A trailing run is followed by end of input, so it is dropped.
    out
}

mod xxh32;
pub use xxh32::xxh32;

/// What one path held at one moment. `File` names its bytes by their SHA-256, which is also the name
/// of the file in the [`ChangeLog`] directory that keeps them.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Held {
    Absent,
    File {
        id: String,
        /// The permission bits, for a file that has to be made again. `None` off Unix.
        mode: Option<u32>,
    },
    /// No version could be recorded.
    Unknown { reason: String },
}

impl Held {
    /// Whether both are known to be the same content. An unknown one is the same as nothing.
    fn same(&self, other: &Held) -> bool {
        match (self, other) {
            (Held::Absent, Held::Absent) => true,
            (Held::File { id, .. }, Held::File { id: other, .. }) => id == other,
            _ => false,
        }
    }

    /// Like [`Held::same`], but a permission-only change is a difference too.
    fn matches(&self, other: &Held) -> bool {
        match (self, other) {
            (
                Held::File { id, mode },
                Held::File {
                    id: other,
                    mode: other_mode,
                },
            ) => id == other && mode == other_mode,
            _ => self.same(other),
        }
    }

    fn is_unknown(&self) -> bool {
        matches!(self, Held::Unknown { .. })
    }

    fn names(&self, version: &str) -> bool {
        matches!(self, Held::File { id, .. } if id == version)
    }
}

/// What `path` holds now, with its bytes when it is a file of at most `max_bytes`.
fn hold(path: &Path, max_bytes: usize) -> (Held, Vec<u8>) {
    let unknown = |reason: String| (Held::Unknown { reason }, Vec::new());
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return (Held::Absent, Vec::new());
        }
        Err(error) => return unknown(format!("it cannot be read: {error}")),
    };
    if !meta.is_file() {
        return unknown("it is not a regular file".to_owned());
    }
    let len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    if len > max_bytes {
        return unknown(format!(
            "it is {} long and the snapshot limit is {}",
            format_size(len),
            format_size(max_bytes)
        ));
    }
    match fs::read(path) {
        Ok(bytes) => {
            let id = version_id(&bytes);
            let mode = mode_of(&meta);
            (Held::File { id, mode }, bytes)
        }
        Err(error) => unknown(format!("it cannot be read: {error}")),
    }
}

fn version_id(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(unix)]
fn mode_of(meta: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(_meta: &fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let Some(mode) = mode else {
        return Ok(());
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: Option<u32>) -> Result<()> {
    Ok(())
}

/// One file the turn changed: what it held before the turn's first change to it and after the last.
#[derive(Clone, Serialize, Deserialize)]
struct Change {
    path: PathBuf,
    before: Held,
    after: Held,
    /// Something other than the turn's own calls changed the file between two of them, so going back
    /// to `before` would lose that change too.
    foreign: bool,
    /// `/undo` put `before` back; the next one puts `after` back.
    undone: bool,
}

/// The file changes of one session's last file-changing turn, on disk, so `/undo` works after a
/// daemon restart.
#[derive(Clone)]
pub struct ChangeLog {
    dir: PathBuf,
    max_bytes: usize,
}

/// What an undo or a redo did: one line per file, and none when nothing is recorded.
pub struct Undone {
    pub redone: bool,
    pub lines: Vec<String>,
}

/// What an undo or a redo did to one file.
enum Step {
    Restored,
    Recreated,
    Removed,
    /// The file already held the version to put back.
    Already,
    /// The file was left as it is, for this reason.
    Left(&'static str),
    /// No version of the file was recorded, for this reason.
    Unrecorded(String),
}

impl ChangeLog {
    pub fn new(scratch_dir: &Path, read: &ReadToolSettings, session_id: &str) -> Self {
        Self {
            dir: scratch_dir.join(STORE_DIR).join(session_id).join(TURN_DIR),
            max_bytes: read.snapshot_max_bytes,
        }
    }

    fn load(&self) -> Result<Vec<Change>> {
        let file = self.dir.join(TURN_FILE);
        let bytes = match fs::read(&file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).with_context(|| format!("reading {}", file.display())),
        };
        serde_json::from_slice(&bytes).with_context(|| format!("reading {}", file.display()))
    }

    fn save(&self, changes: &[Change]) -> Result<()> {
        atomic_replace_private(&self.dir.join(TURN_FILE), &serde_json::to_vec(changes)?)
    }

    fn clear(&self) -> Result<()> {
        match fs::remove_dir_all(&self.dir) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(error).with_context(|| format!("removing {}", self.dir.display()))
            }
            _ => Ok(()),
        }
    }

    /// Records `bytes` as the content `held` names.
    fn keep(&self, held: &Held, bytes: &[u8]) -> Result<()> {
        match held {
            Held::File { id, .. } => atomic_replace_private(&self.dir.join(id), bytes),
            Held::Absent | Held::Unknown { .. } => Ok(()),
        }
    }

    /// The recorded bytes `id` names, refused when they are not whole.
    fn version(&self, id: &str) -> Result<Vec<u8>> {
        let bytes = fs::read(self.dir.join(id)).context("its recorded version cannot be read")?;
        if version_id(&bytes) != id {
            bail!("its recorded version is damaged");
        }
        Ok(bytes)
    }

    /// Puts each file of the turn back to what it held before the turn. When an earlier call did
    /// that, or with `redo`, puts the turn's own versions back instead. A file that no longer holds
    /// what the turn (or the undo) left there is not touched. `cwd` shortens the paths in the lines.
    pub async fn undo(&self, redo: bool, cwd: &Path) -> Result<Undone> {
        let log = self.clone();
        let mut changes = store_task(move || log.load()).await?;
        let redone = redo || changes.iter().any(|change| change.undone);
        let mut order: Vec<usize> = (0..changes.len())
            .filter(|&index| changes[index].undone == redone)
            .collect();
        if !redone {
            order.reverse();
        }
        let base = PathBuf::from(canonical_key(cwd));
        let mut lines = Vec::with_capacity(order.len());
        for index in order {
            let change = changes[index].clone();
            let path = change.path.clone();
            let shown = path.strip_prefix(&base).unwrap_or(&path).display();
            let log = self.clone();
            let step = with_file_mutation_queue(
                &path,
                store_task(move || log.apply(&change, redone)),
            )
            .await;
            let (moved, line, settled) = match step {
                Ok(Step::Restored) => (true, format!("restored {shown}"), false),
                Ok(Step::Recreated) => (true, format!("recreated {shown}"), false),
                Ok(Step::Removed) => (true, format!("removed {shown}"), false),
                Ok(Step::Already) => (
                    false,
                    format!("{shown} already held that version"),
                    redone,
                ),
                Ok(Step::Left(reason)) => (false, format!("skipped {shown}: {reason}"), false),
                Ok(Step::Unrecorded(reason)) => (
                    false,
                    format!("skipped {shown}: no version of it is recorded, {reason}"),
                    false,
                ),
                Err(error) => (false, format!("skipped {shown}: {error:#}"), false),
            };
            lines.push(line);
            if moved || settled {
                changes[index].undone = !redone;
                let (log, saved) = (self.clone(), changes.clone());
                store_task(move || log.save(&saved)).await?;
            }
        }
        Ok(Undone { redone, lines })
    }

    /// Moves one file from the version it should hold now to the other one.
    fn apply(&self, change: &Change, redo: bool) -> Result<Step> {
        let (from, to) = if redo {
            (&change.before, &change.after)
        } else {
            (&change.after, &change.before)
        };
        if let Held::Unknown { reason } = from {
            return Ok(Step::Unrecorded(reason.clone()));
        }
        if change.foreign {
            return Ok(Step::Left(
                "something else changed it between two of the turn's edits",
            ));
        }
        if fs::symlink_metadata(&change.path)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Ok(Step::Left("it is now a symlink"));
        }
        if Path::new(&canonical_key(&change.path)) != change.path {
            return Ok(Step::Left("a parent directory is now a symlink"));
        }
        let (current, bytes) = hold(&change.path, self.max_bytes);
        if current.matches(to) {
            return Ok(Step::Already);
        }
        if !current.matches(from) {
            return Ok(Step::Left(if redo {
                "it changed after the undo"
            } else {
                "it changed after the turn's last edit"
            }));
        }
        match to {
            Held::Unknown { reason } => Ok(Step::Unrecorded(reason.clone())),
            Held::Absent => {
                // The version about to go is recorded first, so the other direction can bring it back.
                self.keep(&current, &bytes)?;
                fs::remove_file(&change.path)
                    .with_context(|| format!("cannot remove {}", change.path.display()))?;
                Ok(Step::Removed)
            }
            Held::File { id, mode } => {
                let version = self.version(id)?;
                self.keep(&current, &bytes)?;
                durable_write(&change.path, &version)?;
                set_mode(&change.path, *mode)?;
                if matches!(current, Held::Absent) {
                    return Ok(Step::Recreated);
                }
                Ok(Step::Restored)
            }
        }
    }
}

/// A path a running call names, with what it held just before the call.
struct Pending {
    path: PathBuf,
    before: Held,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Recording {
    /// The calls that started and have not ended, by call id.
    pending: BTreeMap<String, Vec<Pending>>,
    /// The turn's changes. `None` until its first one, which replaces the last turn's log: a turn
    /// that changes no file leaves that log for `/undo`.
    changes: Option<Vec<Change>>,
}

/// Records one turn's file changes in the session's [`ChangeLog`]: `before` runs right before a call
/// and `after` right after it, so a change between two calls is told apart from the turn's own.
pub struct TurnRecorder {
    log: ChangeLog,
    state: Mutex<Recording>,
}

impl TurnRecorder {
    pub fn new(log: ChangeLog) -> Self {
        Self {
            log,
            state: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Recording> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds what `paths` contain now, before the call `call_id` runs.
    pub async fn before(self: &Arc<Self>, call_id: &str, paths: Vec<PathBuf>) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let (this, call_id) = (Arc::clone(self), call_id.to_owned());
        store_task(move || {
            let mut held: Vec<Pending> = Vec::with_capacity(paths.len());
            for path in paths {
                let path = PathBuf::from(canonical_key(&path));
                if held.iter().any(|pending| pending.path == path) {
                    continue;
                }
                let (before, bytes) = hold(&path, this.log.max_bytes);
                held.push(Pending {
                    path,
                    before,
                    bytes,
                });
            }
            this.lock().pending.insert(call_id, held);
            Ok(())
        })
        .await
    }

    /// Records what the call `call_id` changed. `failed` is whether its result is an error.
    pub async fn after(self: &Arc<Self>, call_id: &str, failed: bool) -> Result<()> {
        let Some(calls) = self.lock().pending.remove(call_id) else {
            return Ok(());
        };
        let this = Arc::clone(self);
        store_task(move || this.record(calls, failed)).await
    }

    /// Records the calls a cancel ended before their `after` ran.
    pub async fn finish(self: &Arc<Self>) -> Result<()> {
        let pending = std::mem::take(&mut self.lock().pending);
        if pending.is_empty() {
            return Ok(());
        }
        let this = Arc::clone(self);
        store_task(move || this.record(pending.into_values().flatten().collect(), true)).await
    }

    fn record(&self, calls: Vec<Pending>, failed: bool) -> Result<()> {
        let mut state = self.lock();
        for call in calls {
            let (after, bytes) = hold(&call.path, self.log.max_bytes);
            // Whether a failed call changed a file no version of which is known cannot be told.
            let unknown = call.before.is_unknown() || after.is_unknown();
            if call.before.same(&after) || (failed && unknown) {
                continue;
            }
            if state.changes.is_none() {
                self.log.clear()?;
            }
            let changes = state.changes.get_or_insert_default();
            // A path whose directory the call made has its real name only now.
            let path = match call.before {
                Held::Absent => PathBuf::from(canonical_key(&call.path)),
                _ => call.path,
            };
            let after = self.kept(after, &bytes);
            let mut replaced = None;
            match changes.iter_mut().find(|change| change.path == path) {
                Some(change) => {
                    change.foreign |= !change.after.matches(&call.before);
                    replaced = Some(std::mem::replace(&mut change.after, after));
                }
                None => changes.push(Change {
                    path,
                    before: self.kept(call.before, &call.bytes),
                    after,
                    foreign: false,
                    undone: false,
                }),
            }
            self.log.save(changes)?;
            // A version between two edits of the turn is never put back, so only the ends are kept.
            if let Some(Held::File { id, .. }) = replaced
                && !changes
                    .iter()
                    .any(|change| change.before.names(&id) || change.after.names(&id))
            {
                let _ = fs::remove_file(self.log.dir.join(&id));
            }
        }
        Ok(())
    }

    /// `held` with its bytes recorded, or an unknown content when they could not be.
    fn kept(&self, held: Held, bytes: &[u8]) -> Held {
        match self.log.keep(&held, bytes) {
            Ok(()) => held,
            Err(error) => Held::Unknown {
                reason: format!("recording it failed: {error:#}"),
            },
        }
    }
}

#[derive(Deserialize)]
struct Args {
    action: String,
    path: Option<String>,
    tag: Option<String>,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["list", "restore", "diff"],
                "description": "list: recorded versions; restore: write a recorded version back to the file; diff: unified diff from a recorded version to the current file"
            },
            "path": {
                "type": "string",
                "description": "File the version belongs to (required for restore and diff)"
            },
            "tag": {
                "type": "string",
                "description": "4-hex content tag of the version (default: newest)"
            }
        },
        "required": ["action"]
    })
}

pub struct SnapshotTool {
    cwd: PathBuf,
    limits: ToolLimits,
    store: SnapshotStore,
    definition: Tool,
    /// The text a cancelled restore fails with, from the text table.
    aborted: String,
    /// Refuses a restore outside the working directory, and every restore when read-only.
    sandbox: Sandbox,
    /// The session index `snapshot` must not read.
    index: Option<crate::env::Refuser>,
}

impl SnapshotTool {
    pub fn new(
        cwd: &Path,
        limits: ToolLimits,
        scratch_dir: &Path,
        aborted: String,
        sandbox: &Sandbox,
        read: &ReadToolSettings,
        bash: &BashConfig,
        index: Option<crate::env::Refuser>,
        session: Session,
    ) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            limits,
            store: SnapshotStore::new(scratch_dir, read, bash, session),
            definition: Tool {
                name: "snapshot".to_owned(),
                description: DESCRIPTION.to_owned(),
                parameters: parameters(),
            },
            aborted,
            sandbox: sandbox.clone(),
            index,
        }
    }

    async fn run(
        &self,
        call_id: &str,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let Args { action, path, tag } = Args::deserialize(args)?;
        match action.as_str() {
            "list" => Ok(reply(self.bounded(self.list()?), None)),
            "restore" => {
                let path = path
                    .as_deref()
                    .ok_or_else(|| anyhow!("snapshot restore requires a path"))?;
                let sandbox = self.sandbox.for_call(call_id);
                self.restore(path, tag.as_deref(), &sandbox, cancel).await
            }
            "diff" => {
                let path = path
                    .as_deref()
                    .ok_or_else(|| anyhow!("snapshot diff requires a path"))?;
                self.diff(path, tag.as_deref(), cancel).await
            }
            other => bail!("unknown snapshot action '{other}': expected list, restore or diff"),
        }
    }

    fn list(&self) -> Result<String> {
        let mut lines = Vec::new();
        for path in self.store.recorded_paths() {
            self.store.walk(&path, |index, entry| {
                let mark = if index == 0 { " *" } else { "" };
                lines.push(format!(
                    "{}  #{}  {}B  {} lines{mark}",
                    path.display(),
                    entry.tag,
                    entry.text.len(),
                    entry.text.lines().count()
                ));
            })?;
        }
        if lines.is_empty() {
            return Ok("no snapshots recorded".to_owned());
        }
        Ok(lines.join("\n"))
    }

    /// The tag and text of the version `tag` names, or the newest when `tag` is absent.
    fn stored(&self, absolute: &Path, path: &str, tag: Option<&str>) -> Result<(String, String)> {
        match tag {
            Some(tag) => {
                let tag = tag.to_ascii_uppercase();
                let text = self
                    .store
                    .get(absolute, &tag)
                    .ok_or_else(|| anyhow!("no snapshot #{tag} recorded for {path}"))?;
                Ok((tag, text))
            }
            None => self
                .store
                .latest(absolute)
                .ok_or_else(|| anyhow!("no snapshot recorded for {path}")),
        }
    }

    async fn restore(
        &self,
        path: &str,
        tag: Option<&str>,
        sandbox: &Sandbox,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        sandbox.check_write(path)?;
        let absolute = resolve_to_cwd(path, &self.cwd)?;
        let found = self.stored(&absolute, path, tag);

        with_file_mutation_queue(&absolute, async {
            throw_if_cancelled(cancel, &self.aborted)?;
            let index = self.index.clone();
            let file = absolute.clone();
            let (tag, stored, current) = blocking(cancel, &self.aborted, move || {
                crate::env::refuse(index.as_ref(), &file)?;
                let (tag, stored) = found?;
                Ok((tag, stored, read_text(&file)?))
            })
            .await?;
            let current = current.unwrap_or_default();
            let (old, new) = (normalize_to_lf(&current), normalize_to_lf(&stored));
            let context = self.store.limits.context_lines;
            let changed = changed_rows(&generate_diff_string(&old, &new, context).diff);
            let patch = generate_unified_patch(path, &old, &new, context);

            if let Some(parent) = absolute.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .with_context(|| format!("cannot create {}", parent.display()))?;
            }
            throw_if_cancelled(cancel, &self.aborted)?;
            let target = absolute.clone();
            let text = stored.clone();
            let index = self.index.clone();
            tokio::task::spawn_blocking(move || {
                crate::env::refuse(index.as_ref(), &target)?;
                anyhow::Ok(durable_write(&target, text.as_bytes()))
            })
            .await
            .with_context(|| format!("cannot write {}", absolute.display()))??
            .with_context(|| format!("cannot write {}", absolute.display()))?;
            // The bytes are on disk; a failed note only costs one more read before a later write.
            let _ = self.store.note_written(&absolute, &stored).await;
            throw_if_cancelled(cancel, &self.aborted)?;

            Ok(reply(
                format!("restored {path} to #{tag} ({changed} lines changed)"),
                Some(json!({ "diff": patch })),
            ))
        })
        .await
    }

    async fn diff(
        &self,
        path: &str,
        tag: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let absolute = resolve_to_cwd(path, &self.cwd)?;
        let found = self.stored(&absolute, path, tag);
        let index = self.index.clone();
        let file = absolute.clone();
        let (tag, stored, current) = blocking(cancel, &self.aborted, move || {
            crate::env::refuse(index.as_ref(), &file)?;
            let (tag, stored) = found?;
            Ok((tag, stored, read_text(&file)?))
        })
        .await?;
        let current = current.ok_or_else(|| anyhow!("{path} does not exist"))?;
        if current == stored {
            return Ok(reply(format!("{path} matches #{tag}"), None));
        }
        let patch = generate_unified_patch(
            path,
            &normalize_to_lf(&stored),
            &normalize_to_lf(&current),
            self.store.limits.context_lines,
        );
        Ok(reply(self.bounded(patch), None))
    }

    /// `text`, cut to the configured limits with a notice when it is over them.
    fn bounded(&self, text: String) -> String {
        let cut = truncate_head(&text, self.limits);
        if !cut.truncated {
            return text;
        }
        format!(
            "{}\n\n[output truncated at {} lines or {}]",
            cut.content,
            self.limits.max_lines,
            format_size(self.limits.max_bytes)
        )
    }
}

impl AgentTool for SnapshotTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    /// Only restore writes the working tree.
    fn is_concurrency_safe(&self, arguments: &JsonObject) -> bool {
        arguments.get("action").and_then(Value::as_str) != Some("restore")
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(call_id, args, cancel))
    }
}

fn reply(text: String, details: Option<Value>) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details,
        is_error: false,
        terminate: false,
    }
}

/// Runs `work` off the one runtime thread. A cancel returns at once and the thread finishes alone;
/// a result already in hand wins.
async fn blocking<T: Send + 'static>(
    cancel: &CancellationToken,
    aborted: &str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let handle = tokio::task::spawn_blocking(work);
    tokio::pin!(handle);
    tokio::select! {
        biased;
        joined = &mut handle => joined?,
        () = cancel.cancelled() => {
            match futures_util::future::FutureExt::now_or_never(&mut handle) {
                Some(joined) => joined?,
                None => bail!(aborted.to_owned()),
            }
        }
    }
}

/// The file's text, or `None` when it does not exist.
fn read_text(path: &Path) -> Result<Option<String>> {
    match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .with_context(|| format!("{} is not UTF-8", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Changed rows of a display diff: the `+` and `-` rows, context rows start with a space.
fn changed_rows(display: &str) -> usize {
    display
        .lines()
        .filter(|line| line.starts_with('+') || line.starts_with('-'))
        .count()
}

