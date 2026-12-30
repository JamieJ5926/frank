//! The Obsidian note channel adapter: a line in the note that starts with the prefix is one inbound
//! prompt, and each reply is appended to the note as an HTML-comment mark carrying the prompt's
//! fingerprint followed by a quoted block. The mark is the only record that a prompt was answered.

use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use frank_chan_types::{
    Account, Capabilities, ChanFuture, ChannelAdapter, ChannelId, ChatKind, InboundMessage,
    InboundSink, MarkdownFlavour, OutboundMessage, Receipt, Sender, Thread,
};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObsidianConfig {
    pub note_path: PathBuf,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    #[serde(default = "default_poll_ms")]
    pub poll_ms: u64,
}

fn default_prefix() -> String {
    "frank: ".to_string()
}

/// Default of `poll_ms`: how often the note is read, in milliseconds.
const DEFAULT_POLL_MS: u64 = 500;

fn default_poll_ms() -> u64 {
    DEFAULT_POLL_MS
}

/// The HTML comment that starts every reply block. It holds the FNV-1a fingerprint of the prompt
/// text the reply answers, in hex, or `none` when no prompt is known. Obsidian hides it in preview.
const REPLY_MARK_START: &str = "<!-- frank-chan-reply ";
const REPLY_MARK_END: &str = " -->";

pub struct ObsidianAdapter {
    id: ChannelId,
    capabilities: Capabilities,
    config: ObsidianConfig,
    offset_path: PathBuf,
}

impl ObsidianAdapter {
    pub fn new(config: ObsidianConfig, offset_path: PathBuf) -> Result<Self> {
        if !config.note_path.is_absolute() {
            bail!("obsidian: notePath must be an absolute path");
        }
        if config.prefix.is_empty() {
            bail!("obsidian: prefix must not be empty");
        }
        if config.prefix.starts_with('>') {
            bail!("obsidian: prefix must not start with '>'");
        }
        if config.poll_ms == 0 {
            bail!("obsidian: pollMs must be greater than 0");
        }
        Ok(Self {
            id: ChannelId::new("obsidian")?,
            capabilities: Capabilities {
                edit: false,
                threads: false,
                markdown: MarkdownFlavour::Plain,
                max_length: usize::MAX,
                typing: false,
                attachments: false,
            },
            config,
            offset_path,
        })
    }

    fn poll(&self) -> Duration {
        Duration::from_millis(self.config.poll_ms)
    }
}

/// Reads the note. A missing note is `None`; an empty note is an empty vector.
async fn read_note(path: &Path) -> Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// 64-bit FNV-1a fingerprint, used to remember the consumed note prefix and to mark a reply.
fn fingerprint(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// What the adapter remembers between polls: where reading resumes and the fingerprint of the bytes
/// before it. The note's reply marks record which prompts were answered.
#[derive(Debug)]
struct NoteState {
    offset: u64,
    digest: Option<u64>,
}

fn parse_state(text: &str) -> Result<NoteState> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        bail!("state is empty");
    }
    if let Ok(offset) = trimmed.parse::<u64>() {
        return Ok(NoteState {
            offset,
            digest: None,
        });
    }
    let mut offset = 0;
    let mut digest = None;
    for token in trimmed.split_whitespace() {
        let (key, value) = token
            .split_once('=')
            .with_context(|| format!("parsing state token `{token}`"))?;
        match key {
            "v" => {
                if value != "2" && value != "3" {
                    bail!("unsupported state version `{value}`");
                }
            }
            "offset" => offset = value.parse().context("parsing state offset")?,
            "digest" => {
                digest = Some(u64::from_str_radix(value, 16).context("parsing state digest")?);
            }
            // Version 2 kept a prompt set here; the reply marks in the note replace it.
            "consumed" => {}
            other => bail!("unknown state key `{other}`"),
        }
    }
    Ok(NoteState { offset, digest })
}

fn persist_state(path: &Path, state: &NoteState) -> Result<()> {
    let digest = state.digest.context("state has no digest")?;
    let text = format!("v=3 offset={} digest={digest:016x}\n", state.offset);
    frank_fs::durable_write::durable_write(path, text.as_bytes())
}

/// One complete line from `start`, as `(end after its newline, line without its line ending)`.
fn next_line(bytes: &[u8], start: usize) -> Option<(usize, &[u8])> {
    let rel = bytes[start..].iter().position(|&b| b == b'\n')?;
    let end = start + rel + 1;
    let mut line = &bytes[start..end - 1];
    if let Some(stripped) = line.strip_suffix(b"\r") {
        line = stripped;
    }
    Some((end, line))
}

/// The value inside a reply mark line, when `line` is one.
fn mark_value(line: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(line).ok()?;
    text.strip_prefix(REPLY_MARK_START)?
        .strip_suffix(REPLY_MARK_END)
}

/// The prompt fingerprint on a reply mark line, when it carries one.
fn mark_hash(line: &[u8]) -> Option<u64> {
    u64::from_str_radix(mark_value(line)?, 16).ok()
}

/// The prompt text on `line`, or `None` when it is not a prompt line. A reply mark line is never a
/// prompt, and a line quoted by a reply starts with `>`, which a prefix may not do.
fn prompt_on(line: &[u8], prefix: &str) -> Option<String> {
    if mark_value(line).is_some() {
        return None;
    }
    let text = String::from_utf8_lossy(line);
    text.strip_prefix(prefix)
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .map(str::to_owned)
}

/// The saved offset when it lies within `bytes` and the bytes before it match the saved fingerprint.
/// `None` means reading restarts at the top of the note.
fn saved_cursor(bytes: &[u8], state: &NoteState) -> Option<usize> {
    let offset = usize::try_from(state.offset).ok()?;
    if offset > bytes.len() {
        return None;
    }
    match state.digest {
        Some(digest) if digest != fingerprint(&bytes[..offset]) => None,
        _ => Some(offset),
    }
}

/// The line start after `offset` when it sits inside a line, or `offset` when it is at a line start
/// or `bytes.len()` when no line ends after it.
fn skip_rest_of_line(bytes: &[u8], offset: usize) -> usize {
    if offset == 0 || bytes[offset - 1] == b'\n' {
        return offset;
    }
    match bytes[offset..].iter().position(|&b| b == b'\n') {
        Some(rel) => offset + rel + 1,
        None => bytes.len(),
    }
}

/// The prompt fingerprint carried by a reply's message id, `<line start>:<16 hex>`.
fn reply_to_hash(reply_to: &str) -> Option<u64> {
    let (_, hash) = reply_to.split_once(':')?;
    u64::from_str_radix(hash, 16).ok()
}

impl ObsidianAdapter {
    /// Delivers the prompt on the line starting at `line_start` in the note snapshot.
    async fn deliver(
        &self,
        account: &Account,
        sink: &dyn InboundSink,
        prompt: &str,
        line_start: usize,
    ) -> Result<()> {
        let hash = fingerprint(prompt.as_bytes());
        let chat = self.config.note_path.file_name().map_or_else(
            || "note".to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        sink.deliver(InboundMessage {
            sender: Sender {
                channel: self.id.clone(),
                account: account.id.clone(),
                id: "obsidian".to_string(),
                name: None,
            },
            thread: Thread { chat, topic: None },
            kind: ChatKind::Direct,
            message_id: format!("{line_start}:{hash:016x}"),
            text: prompt.to_string(),
            mentioned: true,
            attachments: vec![],
            at_ms: frank_types::now_ms(),
        })
        .await?;
        Ok(())
    }

    /// One pass over the note: delivers each new prompt line and persists the state after it.
    async fn poll_once(
        &self,
        account: &Account,
        sink: &dyn InboundSink,
        state: &mut NoteState,
    ) -> Result<()> {
        let Some(bytes) = read_note(&self.config.note_path).await? else {
            return Ok(());
        };
        let Some(offset) = saved_cursor(&bytes, state) else {
            self.restart_from_top(&bytes, account, sink, state).await?;
            return Ok(());
        };
        let mut start = skip_rest_of_line(&bytes, offset);
        while let Some((end, line)) = next_line(&bytes, start) {
            if let Some(prompt) = prompt_on(line, self.config.prefix.as_str()) {
                self.deliver(account, sink, &prompt, start).await?;
                state.offset = u64::try_from(end)?;
                state.digest = Some(fingerprint(&bytes[..end]));
                persist_state(&self.offset_path, state)?;
            }
            start = end;
        }
        let end_offset = u64::try_from(start)?;
        let end_digest = fingerprint(&bytes[..start]);
        if state.offset != end_offset || state.digest != Some(end_digest) {
            state.offset = end_offset;
            state.digest = Some(end_digest);
            persist_state(&self.offset_path, state)?;
        }
        Ok(())
    }

    /// Reads the whole note again after an edit above the cursor or a shorter replacement. A mark
    /// answers only a prompt line that stands before it: each prompt occurrence queues under its
    /// fingerprint, each mark takes the earliest queued one, and the prompts left queued are run.
    async fn restart_from_top(
        &self,
        bytes: &[u8],
        account: &Account,
        sink: &dyn InboundSink,
        state: &mut NoteState,
    ) -> Result<()> {
        let mut queued: BTreeMap<u64, VecDeque<(usize, String)>> = BTreeMap::new();
        let mut start = 0;
        while let Some((end, line)) = next_line(bytes, start) {
            if let Some(prompt) = prompt_on(line, self.config.prefix.as_str()) {
                let hash = fingerprint(prompt.as_bytes());
                queued.entry(hash).or_default().push_back((start, prompt));
            } else if let Some(hash) = mark_hash(line) {
                if let Some(queue) = queued.get_mut(&hash) {
                    let _ = queue.pop_front();
                }
            }
            start = end;
        }
        let mut pending: Vec<(usize, String)> = queued.into_values().flatten().collect();
        pending.sort_by_key(|(line_start, _)| *line_start);
        for (line_start, prompt) in pending {
            self.deliver(account, sink, &prompt, line_start).await?;
        }
        state.offset = u64::try_from(start)?;
        state.digest = Some(fingerprint(&bytes[..start]));
        persist_state(&self.offset_path, state)?;
        Ok(())
    }
}

impl ChannelAdapter for ObsidianAdapter {
    fn id(&self) -> &ChannelId {
        &self.id
    }

    fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    fn receive<'a>(
        &'a self,
        account: &'a Account,
        sink: &'a dyn InboundSink,
    ) -> ChanFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut state = match tokio::fs::read_to_string(&self.offset_path).await {
                Ok(text) => parse_state(&text)
                    .with_context(|| format!("parsing state {}", self.offset_path.display()))?,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    let state = match read_note(&self.config.note_path).await? {
                        Some(bytes) => NoteState {
                            offset: u64::try_from(bytes.len())?,
                            digest: Some(fingerprint(&bytes)),
                        },
                        None => NoteState {
                            offset: 0,
                            digest: Some(fingerprint(&[])),
                        },
                    };
                    persist_state(&self.offset_path, &state)?;
                    state
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("reading {}", self.offset_path.display()));
                }
            };
            loop {
                if let Err(e) = self.poll_once(account, sink, &mut state).await {
                    eprintln!("frank-chan: obsidian: {e:#}");
                }
                tokio::time::sleep(self.poll()).await;
            }
        })
    }

    fn send<'a>(
        &'a self,
        _account: &'a Account,
        out: OutboundMessage,
    ) -> ChanFuture<'a, Result<Receipt>> {
        Box::pin(async move {
            let mut block = String::new();
            block.push_str(REPLY_MARK_START);
            match out.reply_to.as_deref().and_then(reply_to_hash) {
                Some(hash) => block.push_str(&format!("{hash:016x}")),
                None => block.push_str("none"),
            }
            block.push_str(REPLY_MARK_END);
            block.push('\n');
            for line in out.text.split('\n') {
                if line.is_empty() {
                    block.push_str(">\n");
                } else {
                    block.push_str("> ");
                    block.push_str(line);
                    block.push('\n');
                }
            }
            let note = read_note(&self.config.note_path).await?.unwrap_or_default();
            let mut data = Vec::with_capacity(block.len() + 2);
            if !note.is_empty() {
                if !note.ends_with(b"\n") {
                    data.push(b'\n');
                }
                data.push(b'\n');
            }
            data.extend_from_slice(block.as_bytes());
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.config.note_path)
                .await
                .with_context(|| format!("opening {}", self.config.note_path.display()))?;
            file.write_all(&data)
                .await
                .with_context(|| format!("appending to {}", self.config.note_path.display()))?;
            file.flush().await?;
            Ok(Receipt {
                message_id: "note".to_string(),
            })
        })
    }
}
