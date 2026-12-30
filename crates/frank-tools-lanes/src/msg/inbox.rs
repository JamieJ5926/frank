//! Durable per-agent ordered inbox for the messaging hub.
//!
//! Lifted from the donor `crates/frank_orch/src/mail.rs` at commit b134a9536:
//! the same envelope shape and seq-after cursor read, backed by one JSONL file
//! per agent so mail survives a restart.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use frank_fs::durable_write::durable_write;
use frank_types::fnv1a_64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Envelope {
    pub seq: u64,
    pub from: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    /// The sender marked this mail urgent: the root's steering poll steers its running turn at once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub urgent: bool,
    /// Unix ms when the envelope was appended. An envelope written before this field existed has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// The sender fanned this mail out to every inbox (a broadcast or a group send), so it was not
    /// addressed to this agent. A wait on a job does not end for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fanout: bool,
}

/// The mark that says another machine placed the hub agent or lane `id` here. `msg_dir` is the
/// directory every project hub's directory sits in.
pub fn placed_marker(msg_dir: &Path, id: &str) -> PathBuf {
    msg_dir
        .join("placed")
        .join(format!("{:016x}", fnv1a_64(id.as_bytes())))
}

/// The mark of the placed lane that `id` is marked for, or `None`. One placed spawn and its revives
/// share it: a mark holds its file name. Its mtime is when the placing machine was last heard from,
/// its `.jsonl` sibling is the lane's outbox, and its `.ended` sibling says that machine has stopped
/// following.
pub fn placed_owner(msg_dir: &Path, id: &str) -> Option<PathBuf> {
    let name = fs::read_to_string(placed_marker(msg_dir, id)).ok()?;
    Some(msg_dir.join("placed").join(name))
}

/// Appends one message the placed lane `owner` sent to `root`, for the placing machine to read.
pub fn append_placed(owner: &Path, envelope: &Envelope) -> Result<()> {
    let path = owner.with_extension("jsonl");
    let context = || format!("appending {}", path.display());
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(&path)
        .with_context(context)?;
    let mut line = Vec::new();
    // A torn last line must not swallow this one.
    if file.metadata().with_context(context)?.len() > 0 {
        let mut last = [0];
        file.seek(SeekFrom::End(-1)).with_context(context)?;
        file.read_exact(&mut last).with_context(context)?;
        if last != *b"\n" {
            line.push(b'\n');
        }
    }
    serde_json::to_writer(&mut line, envelope).context("encoding envelope")?;
    line.push(b'\n');
    file.write_all(&line).with_context(context)?;
    file.sync_all().with_context(context)
}

/// Up to `limit` messages of the outbox of `owner` that start at byte `after`, oldest first. Each
/// one's `seq` is the byte it ends at, the next read's `after`. Only the unread tail is read.
pub fn read_placed(owner: &Path, after: u64, limit: usize) -> Result<Vec<Envelope>> {
    let path = owner.with_extension("jsonl");
    let context = || format!("reading {}", path.display());
    if file_len(&path)? <= after {
        return Ok(Vec::new());
    }
    let mut reader = BufReader::new(fs::File::open(&path).with_context(context)?);
    reader.seek(SeekFrom::Start(after)).with_context(context)?;
    let (mut at, mut line, mut envelopes) = (after, Vec::new(), Vec::new());
    while envelopes.len() < limit {
        line.clear();
        at += reader.read_until(b'\n', &mut line).with_context(context)? as u64;
        // The end, or a line still being written.
        if !line.ends_with(b"\n") {
            break;
        }
        if let Ok(mut envelope) = serde_json::from_slice::<Envelope>(&line) {
            envelope.seq = at;
            envelopes.push(envelope);
        }
    }
    Ok(envelopes)
}

#[derive(Debug, Default)]
struct Inbox {
    envelopes: Vec<Envelope>,
    /// Highest seq parsed from the file, or assigned by `append`.
    last_seq: u64,
    /// Bytes in the file when it was parsed: the cache is stale once the file grows past this,
    /// which is how another process's appends show up.
    len: u64,
    /// The file ends in a torn line with no newline, so the next append must start a fresh line.
    needs_newline: bool,
}

/// Parsed inboxes are cached per agent. The cursor files are not cached: a cursor read takes
/// `cache`, and a cursor write takes that agent's write lock, so a cursor fsync never holds `cache`.
#[derive(Debug, Clone)]
pub struct InboxStore {
    dir: PathBuf,
    cache: Arc<Mutex<BTreeMap<String, Inbox>>>,
    /// One write lock per agent. `sync_all` runs under this lock, not under `cache`, so one
    /// agent's fsync does not stall every other agent's read.
    writers: Arc<Mutex<BTreeMap<String, Arc<Mutex<()>>>>>,
}

impl InboxStore {
    pub fn open(dir: PathBuf) -> Self {
        Self {
            dir,
            cache: Arc::new(Mutex::new(BTreeMap::new())),
            writers: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// The file `agent`'s mail is kept in.
    pub fn file_of(&self, agent: &str) -> PathBuf {
        inbox_path(&self.dir, &key_of(agent))
    }

    pub fn append(
        &self,
        agent: &str,
        from: &str,
        body: &str,
        reply_to: Option<String>,
        urgent: bool,
        fanout: bool,
    ) -> Result<Envelope> {
        let key = key_of(agent);
        let write_lock = self.writer(&key);
        let _write = write_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let (envelope, line, len_before) = {
            let mut cache = self.lock();
            self.reload_if_grown(&mut cache, &key)?;
            let inbox = self.inbox(&mut cache, &key)?;
            let envelope = Envelope {
                seq: inbox.last_seq + 1,
                from: from.to_owned(),
                body: body.to_owned(),
                reply_to,
                urgent,
                at: Some(frank_types::now_ms()),
                fanout,
            };
            let mut line = String::new();
            if inbox.needs_newline {
                line.push('\n');
            }
            line.push_str(&serde_json::to_string(&envelope).context("encoding envelope")?);
            line.push('\n');
            (envelope, line, inbox.len)
        };
        match self.write_line(&key, line.as_bytes()) {
            Ok(()) => {
                let mut cache = self.lock();
                // Extend the parsed inbox only if no read reloaded it during the write. `len`
                // counts our bytes alone, so another process's append still forces a reload.
                if let Some(inbox) = cache.get_mut(&key).filter(|inbox| inbox.len == len_before) {
                    inbox.envelopes.push(envelope.clone());
                    inbox.last_seq = envelope.seq;
                    inbox.len = len_before + line.len() as u64;
                    inbox.needs_newline = false;
                }
                Ok(envelope)
            }
            Err(error) => {
                let mut cache = self.lock();
                cache.remove(&key);
                Err(error)
            }
        }
    }

    /// The per-agent write lock, created on first append. Held across `write_line` so two appends
    /// to the same agent cannot hand out the same seq. Not held by `read`.
    fn writer(&self, key: &str) -> Arc<Mutex<()>> {
        let mut writers = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
        writers
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn read(&self, agent: &str, after: u64) -> Result<Vec<Envelope>> {
        let key = key_of(agent);
        let mut cache = self.lock();
        // A read must see the other process's appends too, so the grow check runs here and not
        // only on the append path.
        self.reload_if_grown(&mut cache, &key)?;
        let inbox = self.inbox(&mut cache, &key)?;
        Ok(inbox
            .envelopes
            .iter()
            .filter(|envelope| envelope.seq > after)
            .cloned()
            .collect())
    }

    pub fn cursor(&self, agent: &str) -> Result<u64> {
        let key = key_of(agent);
        let _guard = self.lock();
        read_cursor(&self.dir, &key)
    }

    /// The highest seq in the inbox, or 0 when it is empty. Reads the file first, so another
    /// process's appends count.
    pub fn last_seq(&self, agent: &str) -> Result<u64> {
        let key = key_of(agent);
        let mut cache = self.lock();
        self.reload_if_grown(&mut cache, &key)?;
        Ok(self.inbox(&mut cache, &key)?.last_seq)
    }

    /// The seq the root chat has pointed at up to, or 0 when none. Kept beside the read cursor so a
    /// restarted chat does not point at mail it already showed.
    pub fn pointed(&self, agent: &str) -> Result<u64> {
        let key = key_of(agent);
        let _guard = self.lock();
        read_seq(&pointed_path(&self.dir, &key))
    }

    /// Where the reads filtered by one sender have reached, keyed by sender. Kept beside the read
    /// cursor: a filtered read cannot move the cursor without dropping every other sender's mail.
    pub fn filtered(&self, agent: &str) -> Result<BTreeMap<String, u64>> {
        let key = key_of(agent);
        let _guard = self.lock();
        read_filtered(&filtered_path(&self.dir, &key))
    }

    pub fn set_cursor(&self, agent: &str, seq: u64) -> Result<()> {
        self.advance(agent, seq, cursor_path)
    }

    pub fn set_pointed(&self, agent: &str, seq: u64) -> Result<()> {
        self.advance(agent, seq, pointed_path)
    }

    /// Moves `sender`'s filtered position on to `seq`, unless it is already later.
    pub fn set_filtered(&self, agent: &str, sender: &str, seq: u64) -> Result<()> {
        self.locked_write(agent, |key| {
            let path = filtered_path(&self.dir, key);
            let mut positions = read_filtered(&path)?;
            if positions.get(sender).is_some_and(|held| seq <= *held) {
                return Ok(());
            }
            positions.insert(sender.to_owned(), seq);
            let text = serde_json::to_string(&positions).context("encoding filtered positions")?;
            durable_write(&path, text.as_bytes())
        })
    }

    /// Writes `seq` to the seq file `path_of` names, unless the file already holds a later one.
    fn advance(&self, agent: &str, seq: u64, path_of: fn(&Path, &str) -> PathBuf) -> Result<()> {
        self.locked_write(agent, |key| {
            let path = path_of(&self.dir, key);
            if seq <= read_seq(&path)? {
                return Ok(());
            }
            durable_write(&path, seq.to_string().as_bytes())
        })
    }

    /// Runs `write`'s read and write of a position file under a file lock too, because another
    /// Frank process may share the folder: without it a stale writer could move a position back.
    /// The write and its fsync run under that agent's write lock, never under `cache`.
    fn locked_write(&self, agent: &str, write: impl FnOnce(&str) -> Result<()>) -> Result<()> {
        let key = key_of(agent);
        let write_lock = self.writer(&key);
        let _write = write_lock.lock().unwrap_or_else(PoisonError::into_inner);
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let lock_path = self.dir.join(format!("{key}.seq.lock"));
        let lock_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        lock_file
            .lock()
            .with_context(|| format!("locking {}", lock_path.display()))?;
        write(&key)
    }

    /// Drops an agent's cached inbox, and its write lock unless an append or position write
    /// still holds it. The files stay; the next access reads them.
    pub fn forget(&self, agent: &str) {
        let key = key_of(agent);
        self.lock().remove(&key);
        let mut writers = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
        // Replacing a held lock would let a second append hand out the same seq.
        if writers.get(&key).is_some_and(|lock| Arc::strong_count(lock) == 1) {
            writers.remove(&key);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Inbox>> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn inbox<'a>(
        &self,
        cache: &'a mut BTreeMap<String, Inbox>,
        key: &str,
    ) -> Result<&'a mut Inbox> {
        if !cache.contains_key(key) {
            let inbox = load_inbox(&inbox_path(&self.dir, key))?;
            cache.insert(key.to_owned(), inbox);
        }
        Ok(cache.get_mut(key).expect("inserted above"))
    }

    /// Drops a cached inbox whose file no longer matches the length it was parsed at. Two Frank
    /// processes in one working directory share these files, so the cache is only good until the
    /// other process appends: without this re-read, both hand out the same seq and one line is lost.
    fn reload_if_grown(&self, cache: &mut BTreeMap<String, Inbox>, key: &str) -> Result<()> {
        let Some(inbox) = cache.get(key) else {
            return Ok(());
        };
        if inbox.len == file_len(&inbox_path(&self.dir, key))? {
            return Ok(());
        }
        cache.remove(key);
        Ok(())
    }

    fn write_line(&self, key: &str, bytes: &[u8]) -> Result<()> {
        let path = inbox_path(&self.dir, key);
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("appending {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing {}", path.display()))
    }
}

/// Lines that fail to parse are skipped. A crash mid-append leaves a torn trailing line, and
/// it never carries a seq the hub handed out.
fn load_inbox(path: &Path) -> Result<Inbox> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Inbox::default()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    // Streams line by line: the raw file bytes are not kept beside the parsed envelopes.
    let mut reader = BufReader::new(file);
    let mut inbox = Inbox::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        inbox.len += read as u64;
        inbox.needs_newline = !line.ends_with(b"\n");
        let text = String::from_utf8_lossy(&line);
        if let Ok(envelope) = serde_json::from_str::<Envelope>(&text) {
            inbox.last_seq = inbox.last_seq.max(envelope.seq);
            inbox.envelopes.push(envelope);
        }
    }
    Ok(inbox)
}

fn read_cursor(dir: &Path, key: &str) -> Result<u64> {
    read_seq(&cursor_path(dir, key))
}

/// The seq a seq file holds, or 0 when it does not exist yet.
fn read_seq(path: &Path) -> Result<u64> {
    match fs::read_to_string(path) {
        // A torn or garbled cursor would otherwise stop every later read for good; starting over
        // replays mail instead of losing it, and the next set_cursor rewrites the file.
        Ok(text) => Ok(text.trim().parse::<u64>().unwrap_or(0)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// The filtered positions a file holds, empty when it does not exist yet. A garbled file replays
/// mail instead of stopping every read, as a garbled cursor does.
fn read_filtered(path: &Path) -> Result<BTreeMap<String, u64>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_default()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn inbox_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.jsonl"))
}

/// The inbox file's size in bytes, or 0 when it does not exist yet.
fn file_len(path: &Path) -> Result<u64> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn cursor_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.cursor"))
}

fn pointed_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.pointed"))
}

fn filtered_path(dir: &Path, key: &str) -> PathBuf {
    dir.join(format!("{key}.filtered"))
}

/// Keeps `[A-Za-z0-9._-]`; every other byte becomes `_`.
fn sanitize(agent: &str) -> String {
    agent
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
                byte as char
            } else {
                '_'
            }
        })
        .collect()
}

/// The file name an agent's inbox and cursor use. Two ids that sanitize alike (`auth api` and
/// `auth-api`) would otherwise share one inbox and one cursor, so an id that loses no bytes gets
/// its own name and one that does carries a hash of the raw id.
fn key_of(agent: &str) -> String {
    let clean = sanitize(agent);
    if clean == agent {
        return clean;
    }
    format!("{clean}-{:016x}", fnv1a_64(agent.as_bytes()))
}

