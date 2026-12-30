//! The channel state files under `chan.dir`: approved senders, pending pairing requests, the
//! thread map and the kept replies. Each file has one writer, and every save goes through `frank_fs::durable_write::durable_write_private`, which creates a new file owner-only (0600).
//! The files hold ids and codes, and the replies file also holds the text of undelivered replies;
//! still never a token or an absolute path.

use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use frank_chan_types::{
    AccountId, AccountSettings, AllowStore, ChannelId, PAIRING_MAX_PENDING, PairingRequest,
    Sender, ThreadKey, ThreadMap, check_name,
};
#[cfg(unix)]
use frank_proc::process_groups::{Pgid, kill_group};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The usual filesystem limit for one file name, less the 38 bytes durable_write adds for its temp name
/// (a dot, the name, a dot, 32 hex digits and .tmp).
const NAME_MAX: usize = 255 - 38;

/// The marker file in the state directory that says its state file names use `file_part`'s encoding.
const ENCODING_MARKER: &str = ".encoding";
/// The marker content: the version of the encoded state file names.
const ENCODING_MARKER_CONTENT: &str = "file-part-1";

pub struct Store {
    dir: PathBuf,
}

/// One held state lock, of an account's pairing files or of its kept replies. The flock is released
/// when the value drops or the process exits. The lock file is never unlinked or renamed: unlinking
/// would let two processes lock different inodes for the same account and race anyway.
#[allow(dead_code)]
pub struct StateLock {
    file: Option<std::fs::File>,
}

#[cfg(unix)]
impl Drop for StateLock {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            use std::os::unix::io::AsRawFd;
            // SAFETY: the descriptor is open for the life of `file`, and flock takes no pointer.
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

/// One thread-map entry. JSON cannot take a struct as a map key, so the map is saved as a list.
#[derive(Serialize, Deserialize)]
struct ThreadEntry {
    key: ThreadKey,
    session: String,
}

/// Names one inbound message on an account: the message a reply answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageKey {
    pub chat: String,
    pub topic: Option<String>,
    pub message_id: String,
    pub at_ms: u64,
}

/// A kept reply that is due to be sent again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueReply {
    pub id: u64,
    pub to: MessageKey,
    pub text: String,
}

/// What a start finds in the kept replies of one account.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Leftovers {
    /// Messages that already have a computed reply (due or recovered): their turn must not run again.
    pub answered: Vec<MessageKey>,
    /// Replies to send now, oldest first; this resend is already counted.
    pub due: Vec<DueReply>,
    /// Undelivered replies this start gave up on, over the age or the resend limit.
    pub dropped: Vec<MessageKey>,
}

/// One row of the replies file.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct KeptReply {
    id: u64,
    to: MessageKey,
    kept_ms: u64,
    state: ReplyState,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum ReplyState {
    /// Not delivered yet; `resends` counts the starts that have sent it again.
    Pending { text: String, resends: u32 },
    /// A resend delivered it. The row stays so a replayed message does not run its turn again.
    Recovered,
}

impl Store {
    /// The directory must be absolute, and is created if missing; `.encoding` holding `file-part-1` marks the encoded file names.
    /// An existing marker with other content is refused; so is a `.json` or `.lock` entry without the marker, which is otherwise written.
    pub fn new(dir: PathBuf) -> Result<Self> {
        if !dir.is_absolute() {
            bail!("channel store dir {} is not absolute", dir.display());
        }
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating channel store dir {}", dir.display()))?;
        let marker = dir.join(ENCODING_MARKER);
        if marker.exists() {
            let content = std::fs::read_to_string(&marker)
                .with_context(|| format!("reading encoding marker {}", marker.display()))?;
            if content.trim() != ENCODING_MARKER_CONTENT {
                bail!(
                    "encoding marker {} holds {:?}; it must hold {}",
                    marker.display(),
                    content.trim(),
                    ENCODING_MARKER_CONTENT
                );
            }
        } else {
            let mut holds_state = false;
            let entries = std::fs::read_dir(&dir)
                .with_context(|| format!("reading channel store dir {}", dir.display()))?;
            for entry in entries {
                let entry = entry
                    .with_context(|| format!("reading channel store dir {}", dir.display()))?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".json") || name.ends_with(".lock") {
                    holds_state = true;
                    break;
                }
            }
            if holds_state {
                bail!(
                    "channel store dir {} holds .json or .lock files and may hold state written under raw names; move any raw-named store file (<channel>-<account>-*.json) out, check that the remaining files are not raw-named state, then create {} containing {}",
                    dir.display(),
                    ENCODING_MARKER,
                    ENCODING_MARKER_CONTENT
                );
            }
            frank_fs::durable_write::durable_write_private(
                &marker,
                ENCODING_MARKER_CONTENT.as_bytes(),
            )
            .with_context(|| format!("writing encoding marker {}", marker.display()))?;
        }
        Ok(Self { dir })
    }

    fn path(&self, channel: &ChannelId, account: &AccountId, suffix: &str) -> Result<PathBuf> {
        // The one place a state path is made: a bad id is refused here whatever built it.
        check_name(channel.as_str())?;
        check_name(account.as_str())?;
        let name = format!(
            "{}-{}-{}.json",
            file_part(channel.as_str()),
            file_part(account.as_str()),
            suffix
        );
        // One file name holds at most NAME_MAX bytes on the usual filesystems; a longer one would fail on save.
        if name.len() > NAME_MAX {
            bail!(
                "state file name for channel {:?} and account {:?} is {} bytes, over the limit of {} bytes; use a shorter id",
                channel.as_str(),
                account.as_str(),
                name.len(),
                NAME_MAX
            );
        }
        Ok(self.dir.join(name))
    }

    pub fn load_allow(&self, channel: &ChannelId, account: &AccountId) -> Result<AllowStore> {
        read(&self.path(channel, account, "allowFrom")?)
    }

    pub fn save_allow(
        &self,
        channel: &ChannelId,
        account: &AccountId,
        allow: &AllowStore,
    ) -> Result<()> {
        write(&self.path(channel, account, "allowFrom")?, allow)
    }

    pub fn load_pairing(
        &self,
        channel: &ChannelId,
        account: &AccountId,
    ) -> Result<Vec<PairingRequest>> {
        read(&self.path(channel, account, "pairing")?)
    }

    pub fn save_pairing(
        &self,
        channel: &ChannelId,
        account: &AccountId,
        pending: &[PairingRequest],
    ) -> Result<()> {
        write(&self.path(channel, account, "pairing")?, pending)
    }

    /// Takes the cross-process lock serializing pairing/allow transactions for one account.
    /// The sidecar name comes from `path`, so it is the same `{channel}-{account}-pairing.lock`
    /// file on every machine; it is created 0600, never written through `durable_write`, and
    /// never deleted. Non-unix targets no-op.
    pub fn lock_pairing(&self, channel: &ChannelId, account: &AccountId) -> Result<StateLock> {
        self.lock(channel, account, "pairing.lock")
    }

    /// Takes the flock on one account's sidecar file named by `suffix`.
    fn lock(&self, channel: &ChannelId, account: &AccountId, suffix: &str) -> Result<StateLock> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path(channel, account, suffix)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .with_context(|| format!("opening lock {}", path.display()))?;
        // Non-unix is a no-op: the handle alone is kept and `Drop` only flocks on unix.
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: the descriptor is open for the life of `file`, and flock takes no pointer.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(io::Error::last_os_error())
                    .with_context(|| format!("locking {}", path.display()));
            }
        }
        Ok(StateLock { file: Some(file) })
    }

    /// Approves the live request with `code` under the pairing lock: reload, decide, write.
    pub fn approve_pairing(
        &self,
        channel: &ChannelId,
        account: &AccountId,
        code: &str,
        now_ms: u64,
    ) -> Result<Option<String>> {
        let _lock = self.lock_pairing(channel, account)?;
        let mut pending = self.load_pairing(channel, account)?;
        let Some(at) = pending
            .iter()
            .position(|request| request.code == code && request.is_live(now_ms))
        else {
            return Ok(None);
        };
        let request = pending.remove(at);
        let mut allow = self.load_allow(channel, account)?;
        allow.approved.insert(request.sender.id.clone());
        self.save_allow(channel, account, &allow)?;
        self.save_pairing(channel, account, &pending)?;
        Ok(Some(request.sender.id))
    }

    /// Mints a pairing code for `sender` under the pairing lock: reload, decide, write.
    /// `None` means already approved or the pending queue is full.
    pub fn mint_pairing(
        &self,
        channel: &ChannelId,
        account: &AccountId,
        sender: &Sender,
        now_ms: u64,
        make_code: impl FnOnce() -> String,
    ) -> Result<Option<String>> {
        let _lock = self.lock_pairing(channel, account)?;
        let allow = self.load_allow(channel, account)?;
        if allow.approved.contains(&sender.id) {
            return Ok(None);
        }
        let mut pending = self.load_pairing(channel, account)?;
        pending.retain(|request| request.is_live(now_ms));
        if let Some(existing) = pending.iter().find(|r| r.sender.id == sender.id) {
            return Ok(Some(existing.code.clone()));
        }
        if pending.len() >= PAIRING_MAX_PENDING {
            return Ok(None);
        }
        let code = make_code();
        pending.push(PairingRequest::new(code.clone(), sender.clone(), now_ms));
        self.save_pairing(channel, account, &pending)?;
        Ok(Some(code))
    }

    pub fn load_threads(&self, channel: &ChannelId, account: &AccountId) -> Result<ThreadMap> {
        let entries: Vec<ThreadEntry> = read(&self.path(channel, account, "threads")?)?;
        Ok(ThreadMap(
            entries.into_iter().map(|e| (e.key, e.session)).collect(),
        ))
    }

    pub fn save_threads(
        &self,
        channel: &ChannelId,
        account: &AccountId,
        threads: &ThreadMap,
    ) -> Result<()> {
        let entries: Vec<ThreadEntry> = threads
            .0
            .iter()
            .map(|(key, session)| ThreadEntry {
                key: key.clone(),
                session: session.clone(),
            })
            .collect();
        write(&self.path(channel, account, "threads")?, &entries)
    }

    /// The kept replies of one account and their file, under the replies lock held by the result.
    fn locked_replies(
        &self,
        channel: &ChannelId,
        account: &AccountId,
    ) -> Result<(StateLock, PathBuf, Vec<KeptReply>)> {
        let lock = self.lock(channel, account, "replies.lock")?;
        let path = self.path(channel, account, "replies")?;
        let rows = read(&path)?;
        Ok((lock, path, rows))
    }

    /// Keeps a computed reply until it is cleared or marked recovered, and returns its row id.
    pub fn keep_reply(
        &self,
        channel: &ChannelId,
        account: &AccountId,
        to: &MessageKey,
        text: &str,
        now_ms: u64,
    ) -> Result<u64> {
        let (_lock, path, mut rows) = self.locked_replies(channel, account)?;
        let id = rows.iter().map(|row| row.id).max().unwrap_or(0) + 1;
        rows.push(KeptReply {
            id,
            to: to.clone(),
            kept_ms: now_ms,
            state: ReplyState::Pending {
                text: text.to_owned(),
                resends: 0,
            },
        });
        write(&path, &rows)?;
        Ok(id)
    }

    /// Removes a kept reply whose normal send worked. A missing row is fine.
    pub fn clear_reply(&self, channel: &ChannelId, account: &AccountId, id: u64) -> Result<()> {
        let (_lock, path, mut rows) = self.locked_replies(channel, account)?;
        rows.retain(|row| row.id != id);
        write(&path, &rows)
    }

    /// Records that a resend delivered a kept reply, which drops its text. A missing row is fine.
    pub fn mark_recovered(&self, channel: &ChannelId, account: &AccountId, id: u64) -> Result<()> {
        let (_lock, path, mut rows) = self.locked_replies(channel, account)?;
        if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
            row.state = ReplyState::Recovered;
        }
        write(&path, &rows)
    }

    /// Sorts the kept replies at a start: drops the rows past `max_age_secs` or `max_resends`, and
    /// counts one resend for each reply it returns as due. The file is saved before this returns,
    /// so a crash in the middle of the resends still counts them.
    pub fn start_resends(
        &self,
        channel: &ChannelId,
        account: &AccountId,
        now_ms: u64,
        max_resends: u32,
        max_age_secs: u64,
    ) -> Result<Leftovers> {
        let (_lock, path, rows) = self.locked_replies(channel, account)?;
        let mut found = Leftovers::default();
        if rows.is_empty() {
            return Ok(found);
        }
        let max_age_ms = max_age_secs.saturating_mul(1000);
        let mut kept = Vec::with_capacity(rows.len());
        for mut row in rows {
            let expired = now_ms.saturating_sub(row.kept_ms) > max_age_ms;
            match &mut row.state {
                ReplyState::Recovered => {
                    if expired {
                        continue;
                    }
                    found.answered.push(row.to.clone());
                }
                ReplyState::Pending { text, resends } => {
                    if expired || *resends >= max_resends {
                        found.dropped.push(row.to);
                        continue;
                    }
                    *resends += 1;
                    found.answered.push(row.to.clone());
                    found.due.push(DueReply {
                        id: row.id,
                        to: row.to.clone(),
                        text: text.clone(),
                    });
                }
            }
            kept.push(row);
        }
        write(&path, &kept)?;
        Ok(found)
    }
}

/// A missing file is the empty state, so the first run needs no setup.
fn read<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match frank_fs::durable_write::read_private_regular(path)
        .with_context(|| format!("reading {}", path.display()))?
    {
        Some(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
        }
        None => Ok(T::default()),
    }
}

fn write<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    frank_fs::durable_write::durable_write_private(path, &serde_json::to_vec_pretty(value)?)
}

/// One id as a file-name part. Lowercase letters, digits, underscore and dot stay as they are; every
/// other byte, uppercase letters included (so ids that differ only in case stay apart on a
/// case-insensitive filesystem), becomes a percent sign and two hex digits. A part never holds a
/// hyphen, the separator, so two different (channel, account) pairs cannot map to one name.
fn file_part(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'.' {
            out.push(char::from(byte));
        } else {
            write!(out, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    out
}

/// How often a running credential command is checked for an exit or the timeout.
const CREDENTIAL_POLL: Duration = Duration::from_millis(20);

/// Runs the credential argv and succeeds on exit 0 within `settings.credential_timeout_secs`; a
/// command still running at the timeout is killed. Its output is discarded unread, so the token it
/// prints is never returned or printed.
pub fn check_credential(settings: &AccountSettings) -> Result<()> {
    run_credential(&settings.credential, settings.credential_timeout_secs, false).map(drop)
}

/// Runs the credential argv within `timeout_secs` and returns its stdout, the token an adapter sends.
/// The timeout, the kill and the exit-status rules are those of `check_credential`.
pub fn read_credential(argv: &[String], timeout_secs: u64) -> Result<Vec<u8>> {
    run_credential(argv, timeout_secs, true)
}

/// The one credential runner: `capture` keeps stdout, otherwise stdout is discarded unread.
fn run_credential(argv: &[String], secs: u64, capture: bool) -> Result<Vec<u8>> {
    let Some((program, args)) = argv.split_first() else {
        bail!("credential command is empty");
    };
    if secs == 0 {
        bail!("credentialTimeoutSecs must be at least 1");
    }
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(secs))
        .ok_or_else(|| anyhow!("credentialTimeoutSecs {} is too large", secs))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(if capture { Stdio::piped() } else { Stdio::null() })
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().context("running the credential command")?;
    let output = child.stdout.take().map(read_on_thread);
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("waiting for the credential command")?
        {
            break status;
        }
        if Instant::now() >= deadline {
            let stopped = stop(&mut child)?;
            settle_after_kill(stopped, secs)?;
            // The group is dead, so every writer of the pipe is gone and the read ends.
            return collect(output, None, secs);
        }
        thread::sleep(CREDENTIAL_POLL);
    };
    if !status.success() {
        let code = status
            .code()
            .ok_or_else(|| anyhow!("credential command was killed"))?;
        bail!("credential command exited with code {code}");
    }
    // A helper the command left running in its group can hold the stdout pipe open after the
    // command exits 0; the token is the command's output, so the group is stopped before the read.
    #[cfg(unix)]
    if capture && let Some(pgid) = Pgid::new(child.id()) {
        kill_group(pgid);
    }
    collect(
        output,
        Some(deadline.saturating_duration_since(Instant::now())),
        secs,
    )
}

/// Stops a command the deadline reached, with its whole process group on unix so its helpers die too.
fn stop(child: &mut Child) -> Result<ExitStatus> {
    #[cfg(unix)]
    match Pgid::new(child.id()) {
        Some(pgid) => kill_group(pgid),
        None => child.kill().context("stopping the credential command")?,
    }
    #[cfg(not(unix))]
    child.kill().context("stopping the credential command")?;
    child
        .wait()
        .context("waiting for the stopped credential command")
}

/// Reads a command's stdout on its own thread, so a helper that keeps the pipe open cannot hold the
/// deadline hostage in the reader.
fn read_on_thread(mut out: ChildStdout) -> Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = tx.send(out.read_to_end(&mut bytes).map(|_| bytes));
    });
    rx
}

/// The captured stdout. `wait` bounds the read by the deadline; a pipe still open past it is the
/// timeout, not a success.
fn collect(
    output: Option<Receiver<io::Result<Vec<u8>>>>,
    wait: Option<Duration>,
    secs: u64,
) -> Result<Vec<u8>> {
    let Some(rx) = output else {
        return Ok(Vec::new());
    };
    let received = match wait {
        Some(wait) => rx
            .recv_timeout(wait)
            .map_err(|_| anyhow!("credential command timed out after {secs}s"))?,
        None => rx
            .recv()
            .map_err(|_| anyhow!("credential command timed out after {secs}s"))?,
    };
    received.context("reading the credential command output")
}

/// The outcome of a command the deadline stopped. A command that exited 0 just before the kill
/// landed is a success; the kill itself is not a failure.
fn settle_after_kill(status: ExitStatus, secs: u64) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    bail!("credential command timed out after {secs}s")
}

