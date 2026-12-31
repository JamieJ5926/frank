//! The durable descriptor of one daemon session: one JSON file per session under
//! `daemon.dir/sessions/<id>.json`.
//!
//! A descriptor is what lets a restarted daemon find a session again: the project it ran in, the
//! model it ran on, the session file holding its transcript, its title and when a client last used
//! it. Nothing in it is runtime state, so a recovered session is an unloaded entry that costs a
//! file read until a client touches it.
//!
//! Source: old Frank `crates/frank_daemon/src/session_journal.rs` at b134a9536, the descriptor half
//! only. Reshaped: the hashed session key, the owner socket key, the child origin and the todo
//! sidecar are dropped, and one file per session id replaces the key derivation, so the file on
//! disk names the session it belongs to.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use frank_fs::ordered_writer::{Ack, OrderedWriter};
use frank_runtime::overrides::ChatChoices;
use serde::{Deserialize, Serialize};

/// The descriptor schema this build reads and writes.
pub const VERSION: u32 = 1;

/// The directory name, under `daemon.dir`, holding one descriptor per session.
const SESSIONS_DIR: &str = "sessions";
/// The file suffix of a descriptor.
const SUFFIX: &str = ".json";

/// The newest queued save of each descriptor path: its sequence number and bytes.
type Pending = BTreeMap<PathBuf, (u64, Vec<u8>)>;

fn pending() -> MutexGuard<'static, Pending> {
    static PENDING: Mutex<Pending> = Mutex::new(BTreeMap::new());
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The one ordered writer every descriptor write goes through, so saves land in submission order
/// off the daemon loop. `None` when its thread could not start.
fn writer() -> Option<&'static OrderedWriter> {
    static WRITER: OnceLock<Option<OrderedWriter>> = OnceLock::new();
    WRITER
        .get_or_init(|| {
            OrderedWriter::start("frank-descriptor-writer")
                .inspect_err(|error| {
                    eprintln!("frank-daemon: cannot start the descriptor writer thread: {error}");
                })
                .ok()
        })
        .as_ref()
}

fn writer_gone() -> io::Error {
    io::Error::other("the descriptor writer is gone")
}

/// Waits for every queued descriptor write to finish. Call before a process exit or a reload exec
/// that runs no destructors.
pub(crate) fn flush_descriptor_writer() {
    if let Some(writer) = writer() {
        writer.flush();
    }
}

fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    frank_fs::durable_write::atomic_replace(path, bytes).map_err(io::Error::other)
}

/// The persisted identity of one daemon session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    /// The schema version; [`VERSION`] today. A descriptor from another version is left alone.
    pub version: u32,
    /// The session id the transcript carries in its header.
    pub id: String,
    /// The project the session runs in.
    pub cwd: PathBuf,
    /// The agent directory the session was opened under.
    pub agent_dir: PathBuf,
    /// The model the session last ran on.
    pub model: String,
    /// The session file holding the transcript, absent for a session that saves nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<PathBuf>,
    /// The session's name, absent until one is set or the session is compacted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The profile the session was pinned to over `activeProfile`, by `--profile`,
    /// `FRANK_PROFILE` or `/profile`. A session adopted again after a daemon restart builds under
    /// it, so its lanes and revived children keep the profile they started with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// `--offline`: the session was opened offline, so a chat the daemon rebuilds stays offline too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub offline: bool,
    /// What the chat was opened with or last set that the session file does not say: modes, trust,
    /// approval mode and the `--no-*` switches. The chat the daemon loads again runs under them.
    /// Absent from an older descriptor, which loads as a plain chat.
    #[serde(default)]
    pub choices: ChatChoices,
    /// When a client last used the session, in epoch milliseconds. `Target::Continue` takes the
    /// highest.
    pub updated_ms: u64,
    /// A handover cut this session's turn short. The daemon that starts next continues the turn
    /// from the transcript and clears the mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_turn: bool,
    /// The turn the handover cut was an ask round's own turn, not the typed continuation or another
    /// turn. The daemon that starts next resumes it as that ask's round.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_ask: bool,
    /// The newest valid hand-off block the cut round wrote before the handover, kept so the resumed
    /// turn still carries its own round's hand-off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_reply: Option<String>,
    /// A handover left this session's chat owing a wake: results from children it spawned, or a
    /// background job still running. The daemon that starts next re-adopts its job journal,
    /// re-follows those children when it loads the session, and clears the mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub children_owed: bool,
    /// The steering messages queued on the session's chat when the daemon last saved the queue,
    /// oldest first. A daemon that starts next re-queues them on the chat it loads, so they are
    /// delivered by the turn that drains the queue.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_steers: Vec<String>,
    /// The follow-up messages queued on the session's chat when the daemon last saved the queue,
    /// oldest first, restored as `queued_steers` is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_follow_ups: Vec<String>,
    /// The images of each queued steering message, index-aligned with `queued_steers`. Empty when no
    /// queued steer holds an image, so a text-only queue saves as it did before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_steer_images: Vec<Vec<frank_types::ImageContent>>,
    /// The images of each queued follow-up, index-aligned with `queued_follow_ups`, as
    /// `queued_steer_images` is for steers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_follow_up_images: Vec<Vec<frank_types::ImageContent>>,
    /// The entry id of the newest user message on the branch when the queues above were last
    /// saved, `None` in a descriptor written before the mark existed. A daemon that starts next
    /// compares it against the loaded chat's own newest user entry: equal means every saved steer
    /// is still queued undrained, unequal means a steer drained into the transcript after the
    /// save (its drain-time save may not have run) and one held copy is spent dropping it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_steers_at_last_user: Option<String>,
}

/// The descriptor directory inside one daemon directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptors {
    dir: PathBuf,
}

impl Descriptors {
    pub fn new(daemon_dir: &Path) -> Self {
        Self {
            dir: daemon_dir.join(SESSIONS_DIR),
        }
    }

    /// The descriptor path for `id`. The id becomes a file name, so anything but the letters,
    /// digits, `-`, `_` and `.` a session id is made of is refused rather than escaped. A `--session-id`
    /// starts and ends with a letter or digit (`frank_fs::session_id::assert_valid_session_id`), so no dot file results.
    pub fn path(&self, id: &str) -> io::Result<PathBuf> {
        frank_fs::session_id::assert_valid_session_id(id)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        Ok(self.dir.join(format!("{id}{SUFFIX}")))
    }

    /// The path and file bytes of `descriptor`, serialized on the caller.
    fn encode(&self, descriptor: &Descriptor) -> io::Result<(PathBuf, Vec<u8>)> {
        let path = self.path(&descriptor.id)?;
        let mut bytes = serde_json::to_vec(descriptor)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        bytes.push(b'\n');
        Ok((path, bytes))
    }

    /// Queue a write of `descriptor` on the descriptor writer, atomically through frank-fs: a temp
    /// sibling renamed into place, with no flush. A crash leaves a previous descriptor or a new one,
    /// never a torn file. A power loss can leave an empty file, which [`Descriptors::load_all`]
    /// skips; the transcript is a separate file and is not touched.
    ///
    /// A save still queued when a newer one of the same session arrives is skipped, so the writes
    /// that happen keep their submission order. A failed write is logged by the writer thread.
    pub fn save(&self, descriptor: &Descriptor) -> io::Result<()> {
        static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);
        let (path, bytes) = self.encode(descriptor)?;
        let writer = writer().ok_or_else(writer_gone)?;
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
        pending().insert(path.clone(), (seq, bytes));
        writer
            .submit(move || {
                let latest = {
                    let mut pending = pending();
                    match pending.get(&path) {
                        Some((newest, _)) if *newest == seq => pending.remove(&path),
                        _ => None,
                    }
                };
                if let Some((_, bytes)) = latest
                    && let Err(error) = write(&path, &bytes)
                {
                    eprintln!(
                        "frank-daemon: descriptor {} not saved: {error}",
                        path.display()
                    );
                }
            })
            .map_err(|()| writer_gone())
    }

    /// [`Descriptors::save`] for a caller that needs the result: queued behind every earlier save,
    /// and waits for this write.
    pub fn save_checked(&self, descriptor: &Descriptor) -> io::Result<()> {
        let (path, bytes) = self.encode(descriptor)?;
        let writer = writer().ok_or_else(writer_gone)?;
        pending().remove(&path);
        writer
            .submit_and_wait(move || write(&path, &bytes))
            .ok_or_else(writer_gone)?
    }

    /// [`Descriptors::save_checked`] without the wait: the ack resolves once this write has run.
    pub fn save_acked(&self, descriptor: &Descriptor) -> io::Result<Ack<io::Result<()>>> {
        let (path, bytes) = self.encode(descriptor)?;
        let writer = writer().ok_or_else(writer_gone)?;
        pending().remove(&path);
        Ok(writer.submit_acked(move || write(&path, &bytes)))
    }

    /// Remove the descriptor of `id`. A descriptor that is already gone is not an error. A queued
    /// save of it is dropped and one being written is waited for, so none brings the file back.
    pub fn remove(&self, id: &str) -> io::Result<()> {
        let path = self.path(id)?;
        pending().remove(&path);
        flush_descriptor_writer();
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// The saved descriptor of session `id`, or `None` when none is on disk or the file is empty or not JSON.
    /// An empty or non-JSON file is logged once and read as absent, so the reopen builds from the transcript with
    /// default choices. A JSON file of another schema version is refused and left untouched.
    pub fn load(&self, id: &str) -> io::Result<Option<Descriptor>> {
        flush_descriptor_writer();
        let path = self.path(id)?;
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if bytes.iter().all(u8::is_ascii_whitespace) {
            eprintln!("frank-daemon: descriptor {path:?} is empty; reopening {id} from its transcript with default choices");
            return Ok(None);
        }
        if let Err(error) = serde_json::from_slice::<serde::de::IgnoredAny>(&bytes) {
            eprintln!("frank-daemon: descriptor {path:?} is not JSON ({error}); reopening {id} from its transcript with default choices");
            return Ok(None);
        }
        let descriptor: Descriptor = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if descriptor.version != VERSION {
            return Err(io::Error::other(format!(
                "descriptor {path:?} has schema version {}; this build reads version {VERSION}",
                descriptor.version
            )));
        }
        Ok(Some(descriptor))
    }

    /// Every descriptor this build can read, oldest use first. A file this build cannot read or
    /// parse, or one from another schema version, is reported on stderr and skipped: one bad file
    /// must not cost the daemon its other sessions.
    pub fn load_all(&self) -> io::Result<Vec<Descriptor>> {
        flush_descriptor_writer();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut descriptors = Vec::new();
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(error) => {
                    eprintln!(
                        "frank-daemon: ignoring descriptor entry in {}: {error}",
                        self.dir.display()
                    );
                    continue;
                }
            };
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let name = path.display().to_string();
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    eprintln!("frank-daemon: ignoring descriptor {name}: {error}");
                    continue;
                }
            };
            let descriptor: Descriptor = match serde_json::from_slice(&bytes) {
                Ok(descriptor) => descriptor,
                Err(error) => {
                    eprintln!("frank-daemon: ignoring descriptor {name}: {error}");
                    continue;
                }
            };
            if descriptor.version != VERSION {
                eprintln!(
                    "frank-daemon: ignoring descriptor {name}: schema version {}",
                    descriptor.version
                );
                continue;
            }
            descriptors.push(descriptor);
        }
        descriptors.sort_by(|left, right| {
            left.updated_ms
                .cmp(&right.updated_ms)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(descriptors)
    }
}
