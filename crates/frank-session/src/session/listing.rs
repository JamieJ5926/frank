use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hasher};
use std::io;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use frank_types::Message;
use serde::{Deserialize, Serialize};

use super::entries::SessionOrigin;
use super::store::{
    self, NO_MESSAGES, info_from_entries, millis_from_iso8601, read_appended, read_header,
    read_listed,
};
use super::{SessionEntry, SessionHeader, SessionKind};

/// One session in the `/resume` picker: the name, the first message, the message count, the
/// activity and creation times, the project it belongs to, and whether it is a root session, a
/// fork of one, or still empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListing {
    pub path: String,
    pub id: String,
    /// The latest `session_info` name, trimmed. `None` when none is set or it is blank.
    pub name: Option<String>,
    pub first_message: String,
    pub message_count: usize,
    /// Unix milliseconds of the last user or assistant message or `bash_execution` run. A session
    /// without one takes its header time, then its file's mtime.
    pub activity_ms: u64,
    /// Unix milliseconds of the session header's timestamp.
    pub created_ms: u64,
    /// The project directory's name, without the `--` wrapping `default_session_dir` gives it.
    pub project: String,
    /// What the session is, which the picker row shows beside its message count.
    pub kind: SessionKind,
    /// Whether this is a lane's transcript, from its header. Lane views keep such rows; the
    /// `/resume` picker does not list them.
    pub is_lane: bool,
    /// What started the session when it is not an interactive chat, from its header. `None` is
    /// interactive, or a program run from before the field was recorded, which the
    /// `LEGACY_PROGRAM_PREFIXES_ANY_DATE` and `LEGACY_PROGRAM_PREFIXES_BEFORE_ORIGIN` consts tell.
    /// The `/resume` picker lists a print run only once a prompt was typed to it in the chat.
    pub origin: Option<SessionOrigin>,
}

/// How the prompts open that programs sent, in a file whose header has no `origin`, at any date.
/// Nothing else in such a file tells it from a person's chat. Case sensitive.
const LEGACY_PROGRAM_PREFIXES_ANY_DATE: [&str; 6] = [
    "Classify why this coding lane ended without landing its work.",
    "Write a long structured guide to how a build cache keys its entries",
    "This is a test of a tool-run rule.",
    "Read note.txt with the read tool and reply with only the secret word.",
    "The user wants a fresh independent retrospective",
    "Only edit /var/folders/",
];

/// The `Reply with` probes and their kin. A new interactive chat has no `origin` either, so a
/// prompt a person could type would hide that chat until its second message. These count only in
/// a header written before `ORIGIN_RECORDED_AT`. Case sensitive.
const LEGACY_PROGRAM_PREFIXES_BEFORE_ORIGIN: [&str; 4] = [
    "Reply with the single word ok.",
    "reply with the single word ok",
    "Reply with exactly ",
    "What compaction threshold did the user previously request?",
];

/// The `origin` field was first recorded by commit 54ed22798cc (2026-12-17 22:55:46 +1300), which
/// also stamps print-mode sessions with it. A header timestamped before this may lack `origin` and
/// still be a program's; one at or after it is not taken as before `origin`.
const ORIGIN_RECORDED_AT: &str = "2026-12-17T09:55:46Z";

/// Whether a program started a session, and whether it was prompted in the chat since. The `/resume`
/// picker hides a program run nobody prompted.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct RunMarks {
    /// A print-origin session, or one without an origin that the `LEGACY_PROGRAM_PREFIXES_*`
    /// consts match.
    program_run: bool,
    /// Whether a program run holds a chat-prompt marker; `false` for every other session.
    chatted: bool,
}

/// The listing cache, kept as `listing-cache.json` beside the session files so a new process does
/// not parse them again. An entry is reused as it is only while its file's size and mtime are
/// unchanged. A file that has only grown since (`Resume`) is read from where the last read ended,
/// so a long chat that is being written is not parsed again. The file is not `.jsonl`, so listings
/// skip it.
const CACHE_FILE: &str = "listing-cache.json";
/// The format tag; another tag is rebuilt from the session files.
const CACHE_FORMAT: &str = "listing-cache-v6";
/// How far a stored file may grow past its cached size before the cache is rewritten. A smaller
/// lag is read again from the stored offset on the next start, so no row changes.
const CACHE_WRITE_LAG_BYTES: u64 = 1 << 20;

#[derive(Serialize, Deserialize)]
struct CacheFile {
    format: String,
    entries: BTreeMap<String, CacheEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CacheEntry {
    size: u64,
    mtime_ns: u128,
    /// `None` for a file that does not parse, so its failed parse is not repeated on every publish.
    listing: Option<StoredListing>,
    #[serde(default)]
    resume: Option<Resume>,
}

/// Where the next read of an appended file starts, and what the listing needs of the lines before
/// it that its row does not show.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
struct Resume {
    inode: u64,
    /// The offset just past the last whole line read.
    end: u64,
    /// A hash of the bytes before `end`, so a file rewritten in place is read whole again.
    anchor: u64,
    /// The newest user, assistant or `bash_execution` time, `0` with none.
    last_activity: u64,
    user_messages: usize,
    /// Whether a chat-prompt marker was read.
    marked: bool,
}

/// A `SessionListing` without its path, which is computed from the directory on every read.
#[derive(Clone, Serialize, Deserialize)]
struct StoredListing {
    id: String,
    name: Option<String>,
    first_message: String,
    message_count: usize,
    activity_ms: u64,
    created_ms: u64,
    project: String,
    kind: SessionKind,
    is_lane: bool,
    #[serde(default)]
    origin: Option<SessionOrigin>,
    marks: RunMarks,
}

impl SessionListing {
    /// The sessions the `/resume` picker lists, newest activity first: root chat sessions only — no
    /// lane, no fork, no print run that was never prompted in the chat (an old one without an origin
    /// is told by the `LEGACY_PROGRAM_PREFIXES_*` consts), and nothing from a lane worktree project
    /// directory.
    /// `all_projects`
    /// false reads `session_dir` and the folders of the old paths that are symlinks to it; true reads
    /// every project directory under `sessions_root`. A session
    /// file that cannot be read is left out, as `SessionManager::list` leaves it out. The reads stat
    /// the session tree, so the daemon calls this on a blocking thread.
    pub fn in_project_dirs(
        sessions_root: &Path,
        session_dir: &Path,
        all_projects: bool,
    ) -> Vec<Self> {
        let dirs = if all_projects {
            store::project_session_dirs(sessions_root, session_dir)
        } else {
            store::linked_session_dirs(sessions_root, session_dir)
        };
        let mut listings: Vec<Self> = dirs
            .iter()
            .flat_map(|dir| Self::scan(dir))
            .filter(|(listing, marks)| {
                !listing.is_lane
                    && listing.kind != SessionKind::Fork
                    && (marks.chatted || !marks.program_run)
                    && !in_lane_worktree(sessions_root, &listing.project)
            })
            .map(|(listing, _)| listing)
            .collect();
        listings.sort_by_key(|listing| Reverse(listing.activity_ms));
        listings
    }

    /// One listing per readable session file in `dir`, in `SessionManager::list` order. A file that
    /// cannot be read is left out. A `dir` that does not exist yet holds none; one that cannot be
    /// listed or searched is an error.
    pub fn in_dir(dir: &Path) -> io::Result<Vec<Self>> {
        // `scan` skips what it cannot read, which would turn an unreadable folder into an empty one.
        // `dir/.` also needs search permission, without which every file in it is skipped.
        if let Err(error) = fs::read_dir(dir).and_then(|_| fs::metadata(dir.join("."))) {
            return match error.kind() {
                io::ErrorKind::NotFound => Ok(Vec::new()),
                _ => Err(error),
            };
        }
        Ok(Self::scan(dir)
            .into_iter()
            .map(|(listing, _)| listing)
            .collect())
    }

    /// `in_dir`, each row with whether it is a program run and was prompted in the chat.
    fn scan(dir: &Path) -> Vec<(Self, RunMarks)> {
        let files: Vec<_> = store::jsonl_files(dir)
            .into_iter()
            .filter_map(|(path, modified)| {
                let meta = fs::metadata(&path).ok()?;
                Some((path, modified, meta.len(), meta.ino()))
            })
            .collect();
        let cache_path = dir.join(CACHE_FILE);
        let cached = read_cache(&cache_path);
        let mut fresh = BTreeMap::new();
        let mut changed = false;
        let mut listings = Vec::new();
        for (path, modified, size, inode) in files {
            let Some(name) = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            let mtime_ns = mtime_ns(modified);
            let held = cached.get(&name);
            if let Some(entry) =
                held.filter(|entry| entry.size == size && entry.mtime_ns == mtime_ns)
            {
                if let Some(listing) = &entry.listing {
                    let marks = listing.marks;
                    listings.push((
                        listing.clone().into_listing(path.display().to_string()),
                        marks,
                    ));
                }
                fresh.insert(name, entry.clone());
                continue;
            }
            let (listing, resume) =
                match held.and_then(|entry| read_grown(entry, &path, inode, size, modified)) {
                    Some((listing, resume)) => (Some(listing), Some(resume)),
                    None => read_whole(&path, inode, modified)
                        .map_or((None, None), |(listing, resume)| (Some(listing), resume)),
                };
            // A file that cannot be opened is not stored: its failure may be transient (EMFILE, a
            // permission change that leaves size and mtime alone), and a stored miss would hide it
            // from every later listing.
            let unreadable = listing.is_none() && fs::File::open(&path).is_err();
            // A row that can be resumed is stored although the file grew during the read: its
            // size differs, so the next read takes the rest.
            if !unreadable
                && (resume.is_some()
                    || fs::metadata(&path).ok().is_some_and(|meta| {
                        meta.len() == size && meta.modified().ok() == Some(modified)
                    }))
            {
                // Rewrite the cache only when a reader would see a row it does not hold: a new
                // file, a file that started or stopped parsing, or growth past the lag.
                if held.is_none_or(|entry| match (&entry.listing, &listing) {
                    (Some(_), Some(_)) => size.abs_diff(entry.size) >= CACHE_WRITE_LAG_BYTES,
                    _ => true,
                }) {
                    changed = true;
                }
                fresh.insert(
                    name,
                    CacheEntry {
                        size,
                        mtime_ns,
                        listing: listing.clone(),
                        resume,
                    },
                );
            }
            if let Some(listing) = listing {
                let marks = listing.marks;
                listings.push((listing.into_listing(path.display().to_string()), marks));
            }
        }
        if changed || cached.len() != fresh.len() {
            write_cache(&cache_path, fresh);
        }
        listings
    }
}

impl StoredListing {
    fn into_listing(self, path: String) -> SessionListing {
        SessionListing {
            path,
            id: self.id,
            name: self.name,
            first_message: self.first_message,
            message_count: self.message_count,
            activity_ms: self.activity_ms,
            created_ms: self.created_ms,
            project: self.project,
            kind: self.kind,
            is_lane: self.is_lane,
            origin: self.origin,
        }
    }

    /// The row of a session that holds only its header.
    fn blank(path: &Path, header: &SessionHeader) -> Self {
        let project = path
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().trim_matches('-').to_owned())
            .unwrap_or_default();
        Self {
            id: header.id.clone(),
            name: None,
            first_message: NO_MESSAGES.to_owned(),
            message_count: 0,
            activity_ms: 0,
            created_ms: millis_from_iso8601(&header.timestamp),
            project,
            kind: SessionKind::Empty,
            is_lane: header.is_lane(),
            origin: header.origin,
            marks: RunMarks {
                program_run: false,
                chatted: false,
            },
        }
    }

    /// Takes into the row the next `entries` of its file, in file order.
    fn extend(
        &mut self,
        resume: &mut Resume,
        path: &Path,
        header: SessionHeader,
        entries: &[SessionEntry],
        modified: SystemTime,
    ) {
        // An unparsed timestamp (0) is not before `origin`, so no probe hides the session.
        let header_ms = millis_from_iso8601(&header.timestamp);
        let before_origin = header_ms > 0 && header_ms < millis_from_iso8601(ORIGIN_RECORDED_AT);
        let origin = header.origin;
        let info = info_from_entries(path, header, entries, modified);
        self.message_count += info.message_count;
        if self.first_message == NO_MESSAGES {
            self.first_message = info.first_message;
        }
        if info.kind != SessionKind::Empty {
            self.kind = info.kind;
        }
        for entry in entries {
            match entry {
                // The newest name wins; a blank one clears it.
                SessionEntry::SessionInfo(info) => {
                    self.name = info
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned);
                }
                SessionEntry::Message(message) => match &message.message {
                    Message::User(user) => {
                        resume.user_messages += 1;
                        resume.last_activity = resume.last_activity.max(user.timestamp);
                    }
                    Message::Assistant(reply) => {
                        resume.last_activity = resume.last_activity.max(reply.timestamp);
                    }
                    _ => {}
                },
                SessionEntry::BashExecution(run) => {
                    resume.last_activity = resume
                        .last_activity
                        .max(millis_from_iso8601(&run.timestamp));
                }
                _ => {}
            }
            resume.marked |= entry.is_chat_prompt_marker();
        }
        self.activity_ms = [resume.last_activity, header_ms]
            .into_iter()
            .find(|ms| *ms > 0)
            .unwrap_or_else(|| millis_from_iso8601(&info.modified));
        let legacy_program_run = origin.is_none()
            && resume.user_messages == 1
            && opens_like_a_program(&self.first_message, before_origin);
        let program_run = matches!(origin, Some(SessionOrigin::Print)) || legacy_program_run;
        self.marks = RunMarks {
            program_run,
            chatted: program_run && resume.marked,
        };
    }
}

/// A hash of the last bytes of `file` before `end`; `None` when they cannot be read.
fn anchor_of(file: &fs::File, end: u64) -> Option<u64> {
    let mut bytes = [0; 128];
    let len = usize::try_from(end).map_or(bytes.len(), |end| end.min(bytes.len()));
    file.read_exact_at(&mut bytes[..len], end - len as u64)
        .ok()?;
    let mut hash = DefaultHasher::new();
    hash.write(&bytes[..len]);
    Some(hash.finish())
}

/// The row of the whole file at `path`, and where a later read may start.
fn read_whole(
    path: &Path,
    inode: u64,
    modified: SystemTime,
) -> Option<(StoredListing, Option<Resume>)> {
    // The header read is one line: it rejects a file that is no session before the open reads the
    // whole of it.
    read_header(path)?;
    let listed = read_listed(path).ok()?;
    let mut listing = StoredListing::blank(path, &listed.header);
    let mut resume = Resume::default();
    listing.extend(&mut resume, path, listed.header, &listed.entries, modified);
    let resume = listed.end.and_then(|end| {
        let file = fs::File::open(path).ok()?;
        // A pi migration replaces the file during the read, so `inode` is then the old one and
        // the next read is a whole one.
        Some(Resume {
            inode,
            end,
            anchor: anchor_of(&file, end)?,
            ..resume
        })
    });
    Some((listing, resume))
}

/// `entry`'s row with the lines appended to its file since, or `None` when the file is not the one
/// it read with more on the end.
fn read_grown(
    entry: &CacheEntry,
    path: &Path,
    inode: u64,
    size: u64,
    modified: SystemTime,
) -> Option<(StoredListing, Resume)> {
    let mut listing = entry.listing.clone()?;
    let mut resume = entry.resume?;
    if resume.inode != inode || size < resume.end {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    if anchor_of(&file, resume.end)? != resume.anchor {
        return None;
    }
    let header = read_header(path)?;
    let (entries, end) = read_appended(&file, resume.end).ok()?;
    listing.extend(&mut resume, path, header, &entries, modified);
    resume.end = end;
    resume.anchor = anchor_of(&file, end)?;
    Some((listing, resume))
}

/// Whether `first_message`, without the recall block Frank may have put in front of it, starts with
/// one of `LEGACY_PROGRAM_PREFIXES_ANY_DATE`, or, when `before_origin`, with one of
/// `LEGACY_PROGRAM_PREFIXES_BEFORE_ORIGIN`. The block's tags are `SESSION_HISTORY_OPEN` and
/// `SESSION_HISTORY_CLOSE` in `frank-decision`, which this crate's layer row does not allow. The
/// newline is part of the closing tag: a message the block quotes can hold the tag inside a line.
fn opens_like_a_program(first_message: &str, before_origin: bool) -> bool {
    let text = first_message
        .strip_prefix("<session-history>\n")
        .and_then(|block| block.split_once("</session-history>\n"))
        .map_or(first_message, |(_, after)| after.trim_start_matches('\n'));
    LEGACY_PROGRAM_PREFIXES_ANY_DATE
        .iter()
        .any(|prefix| text.starts_with(prefix))
        || (before_origin
            && LEGACY_PROGRAM_PREFIXES_BEFORE_ORIGIN
                .iter()
                .any(|prefix| text.starts_with(prefix)))
}

/// Whether `project` is the listing name of a working directory inside the agent dir's `lanes/`
/// tree, where lane worktrees live (`<agent dir>/lanes/lane-<id>/wt`). A transcript written
/// there is a lane's even when its header carries no lane stamp (a revived lane session, or a
/// helper run started in a lane worktree).
fn in_lane_worktree(sessions_root: &Path, project: &str) -> bool {
    let Some(agent_dir) = sessions_root.parent() else {
        return false;
    };
    let lanes = store::default_session_dir(&agent_dir.join("lanes").to_string_lossy(), sessions_root);
    let Some(name) = lanes.file_name().map(|name| name.to_string_lossy().into_owned()) else {
        return false;
    };
    project.starts_with(&format!("{}-lane-", name.trim_matches('-')))
}

/// A cache file's length, mtime and inode. A change to the file, or its replacement by a rename,
/// changes one of them.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    mtime_ns: u128,
    inode: u64,
}

impl FileStamp {
    /// The stamp of `path`, or `None` when its metadata cannot be read.
    fn of(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            len: meta.len(),
            mtime_ns: mtime_ns(meta.modified().ok()?),
            inode: meta.ino(),
        })
    }
}

/// The cache file this process last read or wrote, with the stamp it had then and its entries.
/// One is kept, as the Sessions panel reads one directory at a time.
struct CacheMemo {
    path: PathBuf,
    stamp: FileStamp,
    entries: Arc<BTreeMap<String, CacheEntry>>,
}

/// Held only to check or replace the memo: never across a file read or a parse, and never together
/// with another lock.
static CACHE_MEMO: Mutex<Option<CacheMemo>> = Mutex::new(None);

/// The cache's entries, or none when the file is missing, unreadable, another version, or not
/// JSON of the expected shape. A cache is rebuilt from the session files, so none of those is an
/// error. A file whose stamp is the memo's is neither read nor parsed again.
fn read_cache(path: &Path) -> Arc<BTreeMap<String, CacheEntry>> {
    // The stamp is taken before the read: a change after it leaves the memo's stamp behind the file,
    // so the next call reads the file again.
    let Some(stamp) = FileStamp::of(path) else {
        return Arc::default();
    };
    let memoised = CACHE_MEMO
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .filter(|memo| memo.path.as_path() == path && memo.stamp == stamp)
        .map(|memo| Arc::clone(&memo.entries));
    if let Some(entries) = memoised {
        return entries;
    }
    let Ok(bytes) = fs::read(path) else {
        return Arc::default();
    };
    let entries = Arc::new(
        serde_json::from_slice::<CacheFile>(&bytes)
            .ok()
            .filter(|file| file.format == CACHE_FORMAT)
            .map(|file| file.entries)
            .unwrap_or_default(),
    );
    *CACHE_MEMO.lock().unwrap_or_else(PoisonError::into_inner) = Some(CacheMemo {
        path: path.to_path_buf(),
        stamp,
        entries: Arc::clone(&entries),
    });
    entries
}

fn write_cache(path: &Path, entries: BTreeMap<String, CacheEntry>) {
    let file = CacheFile {
        format: CACHE_FORMAT.to_owned(),
        entries,
    };
    let Ok(bytes) = serde_json::to_vec(&file) else {
        return;
    };
    // A failed write leaves the listing correct, and the memo as it was; the next run parses the
    // changed files again.
    if frank_fs::durable_write::atomic_replace_private(path, &bytes).is_err() {
        return;
    }
    // The memo takes the stamp of the file just written, so the next scan does not parse it again.
    // A file whose metadata cannot be read after the write is not memoised.
    let stamp = FileStamp::of(path);
    let entries = Arc::new(file.entries);
    *CACHE_MEMO.lock().unwrap_or_else(PoisonError::into_inner) = stamp.map(|stamp| CacheMemo {
        path: path.to_path_buf(),
        stamp,
        entries,
    });
}

/// Nanoseconds since the Unix epoch. A time before the epoch maps to 0.
fn mtime_ns(modified: SystemTime) -> u128 {
    modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
}
