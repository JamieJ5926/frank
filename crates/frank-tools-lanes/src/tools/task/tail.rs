//! The live transcript a `task` card draws under a running child's row: the child's session file
//! (JSONL) is read from the last offset on each poll, at most once per chat.taskTailPollMs (the chat
//! sets that pace), and its assistant text and tool calls become display lines.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use frank_fs::identity::{FileIdentity, file_identity, open_identity};
use frank_fs::path_utils::expand_path;
use frank_types::{AssistantContent, Message};
use serde::Deserialize;
use serde_json::Value;

use super::child::{TaskTranscript, TaskTranscripts};
use super::progress::{fill, tool_summary};
use frank_session::session::entries::SessionEntry;
use frank_tools::archive;
use frank_tools::conflict;
use frank_tool_api::prefix::URL_PREFIX;
use frank_tools::device;
use frank_tools::write::sqlite_target;
use frank_theme::chat_theme::Look;

/// One running child's session file, read up to the byte it was last read to.
pub struct TranscriptTail {
    path: PathBuf,
    /// The session file's descriptor and the identity it was opened under. Kept between polls;
    /// `descriptor` reopens it when the path names another file.
    file: Option<(File, FileIdentity)>,
    offset: u64,
    /// The unterminated last line of what was read; the next poll finishes it.
    partial: Vec<u8>,
    /// Whether the bytes read next start mid-line, so they are dropped up to the line's end.
    skipping: bool,
    lines: VecDeque<String>,
}

impl TranscriptTail {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            offset: 0,
            partial: Vec::new(),
            skipping: false,
            lines: VecDeque::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The open session file, kept between polls. It is reopened when the path names another file: a
    /// A rewrite or a first save renames a new file over the path, and the old descriptor would read
    /// the unlinked file forever. The identity kept with the file is read from its handle, so it names
    /// the file the handle holds even if the path was replaced during the open. `None` while the file
    /// cannot be opened. The bool is true when the file was (re)opened now.
    fn descriptor(&mut self) -> Option<bool> {
        let named = file_identity(&self.path).ok()?;
        if let Some((_, held)) = &self.file
            && held.device == named.device
            && held.index == named.index
        {
            return Some(false);
        }
        let file = File::open(&self.path).ok()?;
        let held = open_identity(&file).ok()?;
        self.file = Some((file, held));
        Some(true)
    }

    /// Starts the tail over at the top of the file, dropping the lines read so far. Returns whether
    /// `lines()` changed.
    fn restart(&mut self) -> bool {
        self.offset = 0;
        self.partial.clear();
        self.skipping = false;
        let changed = !self.lines.is_empty();
        self.lines.clear();
        changed
    }

    /// Reads what the file gained since the last poll, at most `max_bytes` of it, and keeps the last
    /// `keep` display lines. The descriptor is kept between polls, reopened when the path names another
    /// file, and a read happens only when the file grew. Returns whether `lines()` changed. A file that
    /// cannot be opened changes nothing; a replaced file drops its old lines before any read that may
    /// fail, so that failure still reports the change.
    pub fn poll(&mut self, max_bytes: u64, keep: usize, look: &Look) -> bool {
        let Some(reopened) = self.descriptor() else {
            return false;
        };
        let mut changed = reopened && self.restart();
        let Some((file, _)) = self.file.as_mut() else {
            return changed;
        };
        let Ok(len) = file.metadata().map(|meta| meta.len()) else {
            return changed;
        };
        // A file shorter than what was read was replaced: start it over.
        if len < self.offset {
            changed |= self.restart();
        }
        let mut start = self.offset;
        let behind = len - start > max_bytes;
        if behind {
            start = len - max_bytes;
        }
        let mut bytes = Vec::new();
        if len > start {
            let Some((file, _)) = self.file.as_mut() else {
                return changed;
            };
            let read = file
                .seek(SeekFrom::Start(start))
                .and_then(|_| file.by_ref().take(max_bytes).read_to_end(&mut bytes));
            if read.is_err() {
                return changed;
            }
        }

        if len == start {
            return changed;
        }
        self.offset = start + bytes.len() as u64;
        if behind {
            self.partial.clear();
            self.skipping = true;
        }
        if self.skipping {
            match bytes.iter().position(|&b| b == b'\n') {
                Some(end) => {
                    bytes.drain(..=end);
                    self.skipping = false;
                }
                None => bytes.clear(),
            }
        }
        self.partial.extend_from_slice(&bytes);

        let complete_len = self
            .partial
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |end| end + 1);
        for line in self.partial[..complete_len].split(|&b| b == b'\n') {
            for shown in entry_lines(&String::from_utf8_lossy(line), look) {
                self.lines.push_back(shown);
                changed = true;
            }
        }
        self.partial.drain(..complete_len);
        if self.partial.len() as u64 > max_bytes {
            self.partial.clear();
            self.skipping = true;
        }
        while self.lines.len() > keep {
            self.lines.pop_front();
        }
        changed
    }

    pub fn lines(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }
}

/// The display lines one JSONL line gives: the text lines and tool calls of an assistant message.
/// Anything else (another entry type, a line that does not parse, a user or tool-result message,
/// thinking) gives none.
fn entry_lines(line: &str, look: &Look) -> Vec<String> {
    let Ok(SessionEntry::Message(entry)) = serde_json::from_str::<SessionEntry>(line) else {
        return Vec::new();
    };
    let Message::Assistant(reply) = entry.message else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    for block in reply.content {
        match block {
            AssistantContent::Text(text) => {
                for row in text
                    .text
                    .lines()
                    .map(str::trim_end)
                    .filter(|row| !row.is_empty())
                {
                    lines.push(
                        row.chars()
                            .map(|c| if c.is_control() { ' ' } else { c })
                            .collect(),
                    );
                }
            }
            AssistantContent::ToolCall(call) => {
                let summary = tool_summary(&call.name, &call.arguments, look);
                lines.push(fill(&look.task_tail_tool, &[("summary", &summary)]));
            }
            AssistantContent::Thinking(_) => {}
        }
    }
    lines
}

/// The `path` of every `edit` and `write` call in a child's session, deduped, in the order first made.
/// These are the files the child has touched; the card compares them with its brief's `# Target`.
pub fn touched_paths(entries: &[Cow<'_, SessionEntry>]) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    for entry in entries {
        let SessionEntry::Message(entry) = &**entry else {
            continue;
        };
        let Message::Assistant(reply) = &entry.message else {
            continue;
        };
        for block in &reply.content {
            let AssistantContent::ToolCall(call) = block else {
                continue;
            };
            if !matches!(call.name.as_str(), "edit" | "write") {
                continue;
            }
            let Some(path) = call.arguments.get("path").and_then(Value::as_str) else {
                continue;
            };
            // Skip the paths `write` sends to a device, a process, a child or a conflict block, or to a
            // store, not the tree: an `fr://` device (`URL_PREFIX`), `proc://` and `agent://`
            // (matched in `write::run`), a `conflict://` block (`conflict::parse_target`, which also
            // refuses a malformed one, so that write touched nothing), a SQLite selector `db.sqlite:table`
            // (`sqlite_target`) and a zip member `bundle.zip:member` (`archive::target_of`). Any other
            // path, even one with a colon such as `notes/10:30.md`, is a file the write tool counts as
            // touched. A `file://` path names such a local file too (`expand_path`, which `write`
            // resolves it through), so it is normalized to that path: the scheme would never match a
            // Target on the card.
            if device::resolve(path).starts_with(URL_PREFIX)
                || path.starts_with("proc://")
                || path.starts_with("agent://")
                || !matches!(conflict::parse_target(path), Ok(None))
                || !matches!(sqlite_target(path), Ok(None))
                || archive::target_of(path).is_some()
            {
                continue;
            }
            let Some(path) = drift_path(path) else {
                continue;
            };
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

/// The path a touched `edit` or `write` call names, in the form a Target is judged in: a `file://` URL is the local
/// file it names, and an absolute path is its real path (`frank_fs::path_utils::real_path`), so a symlinked spelling
/// of a file matches the same Target. `None` for a `file://` URL that names no local file.
fn drift_path(path: &str) -> Option<String> {
    let local = if path.starts_with("file://") {
        expand_path(path).ok()?.to_string_lossy().into_owned()
    } else {
        path.to_owned()
    };
    let local = if local.starts_with('/') {
        frank_fs::path_utils::real_path(&local)
    } else {
        local
    };
    Some(local.strip_prefix("./").unwrap_or(&local).to_owned())
}

/// A tick's transcript list from a `task` update's details: `Some` for a list update, `None` for a rows
/// update or a final result.
pub fn transcript_list(details: Option<&Value>) -> Option<Vec<TaskTranscript>> {
    TaskTranscripts::deserialize(details?)
        .ok()
        .map(|list| list.transcripts)
}

/// (child index, session file) of every running child in a `task` call's latest transcript list. The
/// list is the source, since the rows carry no path. The index is the child's position in
/// `results`, which is the lane row the card draws it under.
pub fn running_transcripts(details: Option<&Value>) -> Vec<(usize, PathBuf)> {
    transcript_list(details)
        .unwrap_or_default()
        .into_iter()
        .map(|transcript| (transcript.index, transcript.transcript))
        .collect()
}

