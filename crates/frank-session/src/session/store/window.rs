//! The model window of a branch: the messages a request carries, the bytes its entries cost, and
//! the `!` run messages that enter the context.

use std::os::unix::fs::FileExt;

use frank_types::{CONTEXT_LIMIT_PREFIX, status_phrase};

use super::*;
use crate::session::store_caps::resolve_transcript;

thread_local! {
    /// The bytes `read_span_from` has read back from session files on this thread.
    static BODY_BYTES_READ: Cell<u64> = const { Cell::new(0) };
}

/// The bytes of session entry lines read back from files on this thread so far.
pub fn session_body_bytes_read() -> u64 {
    BODY_BYTES_READ.with(Cell::get)
}

pub(super) fn message_json_len(message: &Message) -> usize {
    json_len(message)
}

/// The serialized length of `item`, counted as it is written and never kept as bytes.
pub(super) fn json_len(item: &impl serde::Serialize) -> usize {
    let mut counter = JsonCounter(0);
    serde_json::to_writer(&mut counter, item).expect("a transcript item serializes to JSON");
    counter.0
}

struct JsonCounter(usize);

impl std::io::Write for JsonCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn older_span_bytes(
    session: &SessionManager,
    branch: &[usize],
    window: &[usize],
    included_from: usize,
) -> u64 {
    window[..included_from]
        .iter()
        .map(|&ctx| {
            session.slots[branch[ctx]]
                .span
                .map(|span| span.len)
                .unwrap_or(0)
        })
        .sum()
}

/// Reads back the entry whose line `span` locates in `path`, parsed the way `parse_file` parses a
/// line.
pub(super) fn read_span_from(file: &File, path: &Path, span: Span) -> Result<SessionEntry> {
    let mut line = vec![0u8; usize::try_from(span.len)?];
    file.read_exact_at(&mut line, span.offset)
        .with_context(|| format!("reading session file {}", path.display()))?;
    parse_line(&line, path, span)
}

/// The entry of `line`, the bytes read from `span` of `path`.
fn parse_line(line: &[u8], path: &Path, span: Span) -> Result<SessionEntry> {
    BODY_BYTES_READ.with(|bytes| bytes.set(bytes.get() + span.len));
    // `from_utf8` checks a valid line faster than the lossy decoder, which gives the same text.
    let text =
        std::str::from_utf8(line).map_or_else(|_| String::from_utf8_lossy(line), Cow::Borrowed);
    parse_entry(&text).with_context(|| {
        format!(
            "session entry at byte {} of {}",
            span.offset,
            path.display()
        )
    })
}

impl SessionManager {
    /// Calls `visit` with the entry of each of `indices`, ascending slot numbers, in order. Lines
    /// next to each other in the file are read with one read.
    pub(super) fn visit_bodies(
        &self,
        indices: &[usize],
        mut visit: impl FnMut(&SessionEntry) -> Result<()>,
    ) -> Result<()> {
        let mut file = None;
        let mut lines = Vec::new();
        let mut at = 0;
        while at < indices.len() {
            let index = indices[at];
            let slot = &self.slots[index];
            if let (None, Some(path), Some(span)) = (&slot.body, self.file.as_deref(), slot.span) {
                if file.is_none() {
                    // A file that will not open is left to `body_with`, which has the fallback.
                    file = match &self.access {
                        Access::Reader(Some(pinned)) => pinned.try_clone(),
                        _ => File::open(path),
                    }
                    .ok();
                }
                if let Some(handle) = &file {
                    let mut end = span.offset + span.len;
                    let mut after = at + 1;
                    while let Some(&next) = indices.get(after)
                        && self.slots[next].body.is_none()
                        && let Some(next) = self.slots[next].span
                        // One newline lies between adjacent lines.
                        && next.offset == end + 1
                    {
                        end = next.offset + next.len;
                        after += 1;
                    }
                    lines.resize(usize::try_from(end - span.offset)?, 0);
                    handle
                        .read_exact_at(&mut lines, span.offset)
                        .with_context(|| format!("reading session file {}", path.display()))?;
                    for &index in &indices[at..after] {
                        let line = self.slots[index]
                            .span
                            .context("a session entry in a read run has no span")?;
                        let from = usize::try_from(line.offset - span.offset)?;
                        let to = from + usize::try_from(line.len)?;
                        visit(&parse_line(&lines[from..to], path, line)?)?;
                    }
                    at = after;
                    continue;
                }
            }
            visit(&*self.body_with(index, &mut file)?)?;
            at += 1;
        }
        Ok(())
    }
}

/// The entry of `slot` from the transcript at `path`, after its plain file failed to open with
/// `error`. The sweep compresses an idle transcript in place, so the plain path can be gone while
/// `<name>.jsonl.zst` holds the same entries. That form is parsed whole, not seeked, since a zstd
/// stream has no line offsets. When neither form exists, `error` is the failure.
pub(super) fn compressed_or_missing(
    path: &Path,
    slot: &Slot,
    error: std::io::Error,
) -> Result<Cow<'static, SessionEntry>> {
    let Some(resolved) = resolve_transcript(path) else {
        return Err(error).with_context(|| format!("reading session file {}", path.display()));
    };
    let parsed = parse_file(&resolved, false, false, false)?;
    parsed
        .entries
        .into_iter()
        .map(|(entry, _)| entry)
        .find(|entry| entry.id() == &*slot.head.id)
        .map(Cow::Owned)
        .with_context(|| format!("session entry {} not in {}", slot.head.id, resolved.display()))
}

/// The entry of `slot`, read back from its `span` in `path`. `file` is opened on first use and kept
/// for the caller's loop, so a scan opens the session file once. When the file will not open, the
/// entry comes from `compressed_or_missing`.
pub(super) fn read_span_lazy(
    file: &mut Option<File>,
    path: &Path,
    slot: &Slot,
    span: Span,
) -> Result<Cow<'static, SessionEntry>> {
    let handle = match file {
        Some(handle) => handle,
        None => match File::open(path) {
            Ok(opened) => file.insert(opened),
            Err(error) => return compressed_or_missing(path, slot, error),
        },
    };
    read_span_from(handle, path, span).map(Cow::Owned)
}

/// The indices into `branch` (root to leaf) the model sees, in order: the newest compaction, the
/// kept entries from its `first_kept_entry_id` up to it (system messages dropped), then everything
/// after it. With no compaction on the branch, every index.
pub(super) fn context_window(branch: &[&EntryHead]) -> Vec<usize> {
    let Some(compaction) = branch
        .iter()
        .rposition(|head| head.kind == Kind::Compaction)
    else {
        return (0..branch.len()).collect();
    };
    let first_kept = branch[compaction].first_kept.as_deref();
    let mut window = vec![compaction];
    let mut kept = false;
    for (index, head) in branch[..compaction].iter().enumerate() {
        kept |= Some(&*head.id) == first_kept;
        if kept && head.kind != Kind::Message(Role::System) {
            window.push(index);
        }
    }
    window.extend(compaction + 1..branch.len());
    window
}

/// The entries the model sees on `branch`; see `context_window`. Compaction projects its own
/// in-memory branch with this.
pub(in crate::session) fn context_entries(branch: Vec<&SessionEntry>) -> Vec<&SessionEntry> {
    let mut models = ModelPool::new();
    let heads: Vec<EntryHead> =
        branch.iter().map(|entry| EntryHead::of(entry, &mut models)).collect();
    let refs: Vec<&EntryHead> = heads.iter().collect();
    context_window(&refs)
        .into_iter()
        .map(|index| branch[index])
        .collect()
}

/// The messages with every tool result no tool call on the branch answers removed. A file an older
/// build wrote can hold one (A-28: the append of the assistant message carrying the call was
/// refused, and the result the tool then produced was written anyway), and a model request that
/// carries it is refused with HTTP 400. The entry stays in the tree, because dropping it would
/// break the `parentId` chain the branch walk follows to everything after it.
pub(super) fn without_orphaned_tool_results(messages: Vec<Message>) -> Vec<Message> {
    let mut called: HashSet<String> = HashSet::new();
    for message in &messages {
        if let Message::Assistant(assistant) = message {
            called.extend(assistant.content.iter().filter_map(|block| match block {
                AssistantContent::ToolCall(call) => Some(call.id.clone()),
                _ => None,
            }));
        }
    }
    messages
        .into_iter()
        .filter(|message| match message {
            Message::ToolResult(result) => called.contains(&result.tool_call_id),
            _ => true,
        })
        .collect()
}

/// Replaces the content of a tool result that was withheld because the context window was full.
/// Every other message is left as it is.
pub(super) fn reword_withheld_result(message: &mut Message) {
    let Message::ToolResult(result) = message else {
        return;
    };
    let withheld = matches!(
        result.content.first(),
        Some(UserContent::Text(part)) if part.text.starts_with(CONTEXT_LIMIT_PREFIX)
    );
    if withheld {
        let status = status_phrase(result.details.as_ref(), result.is_error);
        result.content = vec![UserContent::Text(TextContent {
            text: format!(
                "The call finished{status}, but its output was withheld because the context window was full. The conversation has since been compacted and there is room again. Run the call again only if you still need the output and repeating it is safe; never repeat a call with side effects."
            ),
        })];
    }
}

/// Replaces the text of the user message the run edited with `amend.after`: the first one equal to
/// `amend.before` that has `amend.message_timestamp`, when the entry records one. So a later copy of
/// the same text is left alone once a compaction has dropped the edited message. Whether one was
/// replaced.
pub(super) fn apply_brief_amend(messages: &mut [Message], amend: &BriefAmendEntry) -> bool {
    for message in messages.iter_mut() {
        let Message::User(user) = message else {
            continue;
        };
        if amend.message_timestamp.is_none_or(|at| at == user.timestamp)
            && user_message_text(&user.content) == amend.before
        {
            user.content = UserMessageContent::Text(amend.after.clone());
            return true;
        }
    }
    false
}

/// The messages one context entry gives the model. State entries and unknown types give none.
/// `frank-types` has no compaction role, so a summary is a user message. A handoff summary is
/// wrapped in the handoff note, any other in the compacted note; either is followed by the entry's
/// `notice` when it has one, and either comes after the checkpoint system message when the entry
/// carries one. A compaction that is not first in the context was kept inside a newer compaction's
/// range and gives nothing.
pub(in crate::session) fn context_messages(
    entry: &SessionEntry,
    index: usize,
    bash_run_cap: Option<usize>,
) -> Vec<Message> {
    match entry {
        SessionEntry::Message(entry) => vec![entry.message.clone()],
        SessionEntry::Compaction(compaction) if index == 0 => {
            let handoff = compaction
                .method
                .as_ref()
                .is_some_and(CompactionMethod::is_handoff);
            let (prefix, suffix) = if handoff {
                (HANDOFF_SUMMARY_PREFIX, HANDOFF_SUMMARY_SUFFIX)
            } else {
                (COMPACTION_SUMMARY_PREFIX, COMPACTION_SUMMARY_SUFFIX)
            };
            let mut text = format!("{prefix}{}{suffix}", compaction.summary);
            if let Some(notice) = compaction.notice.as_deref() {
                text.push_str("\n\n");
                text.push_str(notice);
            }
            let summary = Message::User(UserMessage {
                content: UserMessageContent::Blocks(vec![UserContent::Text(TextContent { text })]),
                timestamp: millis_from_iso8601(&compaction.timestamp),
            });
            match &compaction.system_message {
                Some(system) => vec![Message::System(system.clone()), summary],
                None => vec![summary],
            }
        }
        SessionEntry::BashExecution(entry) => bash_context_message(entry, bash_run_cap)
            .into_iter()
            .collect(),
        SessionEntry::BranchSummary(entry) => {
            let text = format!(
                "{BRANCH_SUMMARY_PREFIX}{}{BRANCH_SUMMARY_SUFFIX}",
                entry.summary
            );
            vec![Message::User(UserMessage {
                content: UserMessageContent::Blocks(vec![UserContent::Text(TextContent { text })]),
                timestamp: millis_from_iso8601(&entry.timestamp),
            })]
        }
        SessionEntry::Compaction(_)
        | SessionEntry::RequestEnvelope(_)
        | SessionEntry::Call(_)
        | SessionEntry::ModelChange(_)
        | SessionEntry::ThinkingLevelChange(_)
        | SessionEntry::SessionInfo(_)
        // A goal never enters model context: the round prompt carries the objective and the last
        // handoff, so the record would only repeat them.
        | SessionEntry::Goal(_)
        | SessionEntry::Asks(_)
        | SessionEntry::BriefAmend(_)
        | SessionEntry::FixedContextNote(_)
        | SessionEntry::Label(_)
        | SessionEntry::SystemPrompt(_)
        | SessionEntry::Unknown(_) => Vec::new(),
    }
}

/// The model text of a `!` or `!!` run, cut to `cap` bytes: the bash tool's head and tail around its
/// omission marker. The output is cut before it is framed, so a rebuild never formats a whole long
/// run. `None` keeps the text whole.
fn run_text(run: &BashRun, cap: Option<usize>) -> String {
    let Some(cap) = cap else {
        return run.model_text();
    };
    let budget = cap.saturating_sub(OMISSION_MARKER.len());
    let Some(cut) = truncate_head_tail(&run.output, budget) else {
        return run.model_text();
    };
    let text = run.model_text_with(&format!("{}{OMISSION_MARKER}{}", cut.head, cut.tail));
    if text.len() <= cap {
        return text;
    }
    let Some(cut) = truncate_head_tail(&text, budget) else {
        return text;
    };
    format!("{}{OMISSION_MARKER}{}", cut.head, cut.tail)
}

/// The model message of a `!` or `!!` run, or `None` when the run is excluded from context.
pub(in crate::session) fn bash_context_message(
    entry: &BashExecutionEntry,
    bash_run_cap: Option<usize>,
) -> Option<Message> {
    (!entry.run.exclude_from_context).then(|| {
        Message::User(UserMessage {
            content: UserMessageContent::Text(run_text(&entry.run, bash_run_cap)),
            timestamp: millis_from_iso8601(&entry.timestamp),
        })
    })
}
