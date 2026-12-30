use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use frank_types::Message;
use serde::{Deserialize, Serialize};

use super::entries::SessionOrigin;
use super::store::{self, info_from_entries, millis_from_iso8601, read_header};
use super::{SessionEntry, SessionHeader, SessionKind, SessionManager};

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
/// not parse them again. An entry is reused only while its file's size and mtime are unchanged,
/// because those are what a rewritten session changes. The file is not `.jsonl`, so listings
/// skip it.
const CACHE_FILE: &str = "listing-cache.json";
/// The format tag; another tag is rebuilt from the session files.
const CACHE_FORMAT: &str = "listing-cache-v6";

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

impl StoredListing {
    fn from_listing(listing: &SessionListing, marks: RunMarks) -> Self {
        Self {
            id: listing.id.clone(),
            name: listing.name.clone(),
            first_message: listing.first_message.clone(),
            message_count: listing.message_count,
            activity_ms: listing.activity_ms,
            created_ms: listing.created_ms,
            project: listing.project.clone(),
            kind: listing.kind,
            is_lane: listing.is_lane,
            origin: listing.origin,
            marks,
        }
    }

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
                let size = fs::metadata(&path).ok()?.len();
                Some((path, modified, size))
            })
            .collect();
        let cache_path = dir.join(CACHE_FILE);
        let cached = read_cache(&cache_path);
        let mut fresh = BTreeMap::new();
        let mut changed = false;
        let mut listings = Vec::new();
        for (path, modified, size) in files {
            let Some(name) = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
            else {
                continue;
            };
            let mtime_ns = mtime_ns(modified);
            if let Some(entry) = cached
                .get(&name)
                .filter(|entry| entry.size == size && entry.mtime_ns == mtime_ns)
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
            changed = true;
            // The header read is one line: it rejects a file that is no session before the open
            // reads the whole of it.
            let listing = read_header(&path).and_then(|header| {
                let manager = SessionManager::open_read_only(&path).ok()?;
                Self::new(&path, header, modified, &manager).ok()
            });
            // A file that cannot be opened is not stored: its failure may be transient (EMFILE, a
            // permission change that leaves size and mtime alone), and a stored miss would hide it
            // from every later listing.
            let unreadable = listing.is_none() && fs::File::open(&path).is_err();
            if !unreadable
                && fs::metadata(&path).ok().is_some_and(|meta| {
                    meta.len() == size && meta.modified().ok() == Some(modified)
                })
            {
                fresh.insert(
                    name,
                    CacheEntry {
                        size,
                        mtime_ns,
                        listing: listing
                            .as_ref()
                            .map(|(listing, marks)| StoredListing::from_listing(listing, *marks)),
                    },
                );
            }
            listings.extend(listing);
        }
        if changed || cached.len() != fresh.len() {
            write_cache(&cache_path, fresh);
        }
        listings
    }

    fn new(
        path: &Path,
        header: SessionHeader,
        modified: SystemTime,
        manager: &SessionManager,
    ) -> Result<(Self, RunMarks)> {
        let name = manager.session_name();
        let entries = manager.entries()?;
        let info = info_from_entries(path, header, entries.iter().map(|entry| &**entry), modified);
        let origin = manager.header().origin;
        // An unparsed timestamp (0) is not before `origin`, so no probe hides the session.
        let header_ms = millis_from_iso8601(&manager.header().timestamp);
        let before_origin = header_ms > 0 && header_ms < millis_from_iso8601(ORIGIN_RECORDED_AT);
        let legacy_program_run = origin.is_none()
            && opens_like_a_program(&info.first_message, before_origin)
            && entries
                .iter()
                .filter(|entry| {
                    matches!(&***entry, SessionEntry::Message(message)
                        if matches!(message.message, Message::User(_)))
                })
                .count()
                == 1;
        let program_run = matches!(origin, Some(SessionOrigin::Print)) || legacy_program_run;
        let chatted = program_run && entries.iter().any(|entry| entry.is_chat_prompt_marker());
        let last_activity = entries
            .iter()
            .filter_map(|entry| match &**entry {
                SessionEntry::Message(message) => match &message.message {
                    Message::User(user) => Some(user.timestamp),
                    Message::Assistant(reply) => Some(reply.timestamp),
                    _ => None,
                },
                SessionEntry::BashExecution(run) => Some(millis_from_iso8601(&run.timestamp)),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let activity_ms = [
            last_activity,
            millis_from_iso8601(&manager.header().timestamp),
        ]
        .into_iter()
        .find(|ms| *ms > 0)
        .unwrap_or_else(|| millis_from_iso8601(&info.modified));
        let created_ms = millis_from_iso8601(&info.created);
        let project = Path::new(&info.path)
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().trim_matches('-').to_owned())
            .unwrap_or_default();
        let listing = Self {
            path: info.path.clone(),
            id: info.id.clone(),
            name,
            first_message: info.first_message.clone(),
            message_count: info.message_count,
            activity_ms,
            created_ms,
            project,
            kind: info.kind,
            is_lane: manager.header().is_lane(),
            origin,
        };
        Ok((
            listing,
            RunMarks {
                program_run,
                chatted,
            },
        ))
    }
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

/// The cache's entries, or none when the file is missing, unreadable, another version, or not
/// JSON of the expected shape. A cache is rebuilt from the session files, so none of those is an
/// error.
fn read_cache(path: &Path) -> BTreeMap<String, CacheEntry> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<CacheFile>(&bytes).ok())
        .filter(|file| file.format == CACHE_FORMAT)
        .map(|file| file.entries)
        .unwrap_or_default()
}

fn write_cache(path: &Path, entries: BTreeMap<String, CacheEntry>) {
    let file = CacheFile {
        format: CACHE_FORMAT.to_owned(),
        entries,
    };
    if let Ok(bytes) = serde_json::to_vec(&file) {
        // A failed write leaves the listing correct; the next run parses the changed files again.
        let _ = frank_fs::durable_write::atomic_replace_private(path, &bytes);
    }
}

/// Nanoseconds since the Unix epoch. A time before the epoch maps to 0.
fn mtime_ns(modified: SystemTime) -> u128 {
    modified
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos())
}
