//! The report a settled lane stores for `--report`, the task result and the mail pointer. `report_of`
//! lives in this module; the same receipt reader is in `tools/check-receipts.py` (`transcript_texts`).

use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{Read, Seek};
use std::path::Path;

use frank_types::{AssistantContent, Message};

use super::compaction::assistant_text;
use super::entries::{CURRENT_SESSION_VERSION, SessionEntry, SessionHeader};
use super::store::{parse_entry_line, user_message_text, Kind, SessionManager};

mod openers;
pub use openers::{opens_report, opens_submitted_report};
use openers::{first_opener, opens_already_fixed};

mod verdicts;
pub use verdicts::{
    accepted_yield_datas, ends_with_verdict, ending_verdict_line, ending_verdict_word, has_torn_record,
    reviewer_signals, reopened_rounds, reviewer_verdict_line, reviewer_verdict_of, reviewer_verdict_of_transcript,
    reviewer_verdict_sha_of_transcript, round_transcript, REVIEW_ROUND, reviewer_verdict_line_at, run_yield_data, run_yield_recovery, transcript_verdict_sha, transcript_verdict_word, verdict_line,
    YieldRecovery,
    verdict_line_sha, verdict_of_recorded, verdict_of_signals, verdict_of_verifier_signals, verdict_prose_lines, verdict_word,
    PICTURES_DETAIL, verifier_bash_runs, verifier_report_images, verifier_verdict_word, yield_report_images, ReviewerSignals,
    VerifierSignals,
};

/// The `yield` tool's name. A yield accepted over a refusal it spent carries a marker on its own result,
/// stamped by the tool, so this reader never matches the report text for it: `details.yield.blocked_accepted_over`
/// for a capped `BLOCKED`, `details.yield.ready_accepted_over` for a `READY` over a failing ready check.
const YIELD_TOOL: &str = "yield";

/// The `customType` of the entry a settle writes when a hand-in it accepted, a `yield` or a stop's own text, left
/// todo items blocked or dropped. Its content is their `Todo items left unfinished:` block. An empty one ends the
/// lines of an earlier hand-in: the stop it follows left nothing.
pub const TODO_LEFT: &str = "todo-left";

/// The content of a `todo-left` entry, `None` for any other entry.
fn todo_left_lines(entry: &SessionEntry) -> Option<&str> {
    let SessionEntry::Unknown(entry) = entry else {
        return None;
    };
    if entry.kind != "custom" || entry.rest.get("customType")?.as_str()? != TODO_LEFT {
        return None;
    }
    entry.rest.get("content")?.as_str()
}

/// Whether `message` is the result of a `yield` the tool accepted. A refused one leaves the report before it standing.
fn is_accepted_yield(message: &Message) -> bool {
    matches!(message, Message::ToolResult(result) if result.tool_name == YIELD_TOOL && !result.is_error)
}

/// The lines of the branch's newest `todo-left` entry, `None` when a `yield` was accepted after it: that hand-in
/// has lines of its own, or none.
pub fn todo_left(session: &SessionManager) -> anyhow::Result<Option<String>> {
    let custom = session.entries_of_kinds(true, |kind| kind == Kind::Unknown)?;
    let Some((id, lines)) = custom
        .iter()
        .rev()
        .find_map(|entry| Some((entry.id(), todo_left_lines(entry)?)))
    else {
        return Ok(None);
    };
    for message in messages_until(session, Some(id)) {
        if is_accepted_yield(&message?) {
            return Ok(None);
        }
    }
    Ok((!lines.is_empty()).then(|| lines.to_owned()))
}

/// `todo_left` over a transcript's text, for the one run `run_yield_data` reads: the entries stamped from `start`
/// to `settled_at` (unix seconds).
pub fn todo_left_in_run(text: &str, start: Option<u64>, settled_at: Option<u64>) -> Option<String> {
    let entries = text
        .lines()
        .rev()
        .filter(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .is_ok_and(|entry| verdicts::in_run(&entry, start, settled_at))
        })
        .filter_map(parse_entry_line);
    for entry in entries {
        if matches!(&entry, SessionEntry::Message(message) if is_accepted_yield(&message.message)) {
            return None;
        }
        if let Some(lines) = todo_left_lines(&entry) {
            return (!lines.is_empty()).then(|| lines.to_owned());
        }
    }
    None
}

/// `report` with the `todo-left` lines under it, so its opening line stays first. The lines alone when there is no
/// report.
pub fn with_todo_left(report: Option<String>, lines: Option<&str>) -> Option<String> {
    match (report, lines) {
        (Some(report), Some(lines)) => Some(format!("{report}\n\n{lines}")),
        (report, lines) => report.or_else(|| lines.map(str::to_owned)),
    }
}

/// The yield payload `data` as the parent of a lane whose output is `output` reads it. A yielded object reaches
/// the parent whole, with its findings. Its `report` takes the output when the two differ, because the parent reads
/// the report as the output. A yield that is not an object takes the output text in its place.
pub fn data_with_output(output: Option<&str>, data: &Option<serde_json::Value>) -> Option<serde_json::Value> {
    match (output, data) {
        (Some(text), Some(serde_json::Value::Object(map)))
            if frank_types::yield_report(data).is_some_and(|report| report != text) =>
        {
            let mut map = map.clone();
            map.insert("report".to_owned(), serde_json::Value::String(text.to_owned()));
            Some(serde_json::Value::Object(map))
        }
        (Some(text), data)
            if !matches!(data, Some(serde_json::Value::Object(_)))
                && frank_types::yield_report(data).as_deref() != Some(text) =>
        {
            Some(serde_json::Value::String(text.to_owned()))
        }
        _ => data.clone(),
    }
}

/// The typed accepted-yield recovery of one run, with its run-bounded `todo-left` lines merged into an
/// accepted payload just as the live settle does. A cleared request keeps its boundary for the report fallback.
pub fn run_yield_recovery_with_todo_left(
    text: &str,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> YieldRecovery {
    let data = match run_yield_recovery(text, start, settled_at) {
        YieldRecovery::Accepted { data } => data,
        other => return other,
    };
    let Some(data) = data else {
        return YieldRecovery::Accepted { data: None };
    };
    let data = Some(data);
    let report = frank_types::yield_report(&data).or_else(|| frank_types::yield_payload_text(&data));
    let lines = todo_left_in_run(text, start, settled_at);
    if lines.is_none() {
        return YieldRecovery::Accepted { data };
    }
    let output = with_todo_left(report, lines.as_deref());
    YieldRecovery::Accepted {
        data: data_with_output(output.as_deref(), &data),
    }
}

/// The accepted yield payload of one run, with its run-bounded `todo-left` lines merged into the output just as
/// the live settle does. A missing yield stays `None`; a payload with no report can still carry the lines.
pub fn run_yield_data_with_todo_left(
    text: &str,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> Option<serde_json::Value> {
    run_yield_recovery_with_todo_left(text, start, settled_at).into_data()
}

/// The delivered report, else the lane's last text unless it is a resubmit note, as `report_in` reads it, with its
/// hand-in's `todo-left` lines under it.
pub fn shown_report(session: &SessionManager) -> anyhow::Result<Option<String>> {
    let report = match delivered_report(session)? {
        Some(report) => Some(report),
        None => report_in(&session.entries()?).filter(|text| !is_resubmit_note(text)),
    };
    Ok(with_todo_left(report, todo_left(session)?.as_deref()))
}

/// The active branch's entries after `boundary`, or `None` when that entry is not on the branch.
fn entries_after_boundary<'a>(
    session: &'a SessionManager,
    boundary: &str,
) -> anyhow::Result<Option<Vec<Cow<'a, SessionEntry>>>> {
    let entries = session.entries_of_kinds(true, |_| true)?;
    let Some(at) = entries.iter().position(|entry| entry.id() == boundary) else {
        return Ok(None);
    };
    Ok(Some(entries.into_iter().skip(at + 1).collect()))
}

/// The newest `todo-left` lines in an already bounded branch slice, with the same accepted-yield precedence as
/// `todo_left`, but without reading an older request's notes.
fn todo_left_in_entries(entries: &[Cow<'_, SessionEntry>]) -> Option<String> {
    for entry in entries.iter().rev() {
        if matches!(&**entry, SessionEntry::Message(message) if is_accepted_yield(&message.message)) {
            return None;
        }
        if let Some(lines) = todo_left_lines(&**entry) {
            return (!lines.is_empty()).then(|| lines.to_owned());
        }
    }
    None
}

/// The delivered report, else the last text, read only after a cleared request's boundary. This keeps an older
/// accepted yield or its todo-left lines from becoming the replacement request's fallback report.
pub fn shown_report_since(
    session: &SessionManager,
    boundary: &str,
) -> anyhow::Result<Option<String>> {
    let Some(entries) = entries_after_boundary(session, boundary)? else {
        return Ok(None);
    };
    let messages = entries.iter().rev().filter_map(|entry| match &**entry {
        SessionEntry::Message(message) => Some(Ok(message.message.clone())),
        _ => None,
    });
    let report = match delivered_in(messages)? {
        Some(report) => Some(report),
        None => report_in(&entries).filter(|text| !is_resubmit_note(text)),
    };
    Ok(with_todo_left(report, todo_left_in_entries(&entries).as_deref()))
}

/// The active branch's entries stamped in one run's inclusive bounds.
fn run_entries<'a>(
    session: &'a SessionManager,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> anyhow::Result<Vec<Cow<'a, SessionEntry>>> {
    Ok(session
        .entries_of_kinds(true, |_| true)?
        .into_iter()
        .filter(|entry| verdicts::in_run_stamp(entry.timestamp(), start, settled_at))
        .collect())
}

/// The lane row's report, read only from entries in the row's own run. A revive shares the
/// transcript with its successor, so an unbounded row lookup can otherwise find the successor's reply.
pub fn row_report_run(
    session: &SessionManager,
    line: Option<&str>,
    clip: fn(&str) -> String,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> anyhow::Result<Option<String>> {
    let Some(line) = line.filter(|line| !line.is_empty()) else {
        return Ok(None);
    };
    let entries = run_entries(session, start, settled_at)?;
    let messages = entries.iter().rev().filter_map(|entry| match &**entry {
        SessionEntry::Message(message) => Some(Ok(message.message.clone())),
        _ => None,
    });
    match row_in(messages, line, clip)? {
        Some(reply) => Ok(with_todo_left(
            Some(reply),
            todo_left_in_entries(&entries).as_deref(),
        )),
        None => Ok(None),
    }
}

/// The fallback report from one run, optionally after a cleared request's boundary. The upper
/// timestamp bound is required as well as the ID cut: a revive's successor shares the transcript.
pub fn shown_report_run(
    session: &SessionManager,
    fallback_boundary: Option<&str>,
    start: Option<u64>,
    settled_at: Option<u64>,
) -> anyhow::Result<Option<String>> {
    let entries = run_entries(session, start, settled_at)?;
    let entries = match fallback_boundary {
        Some(boundary) => {
            let Some(at) = entries.iter().position(|entry| entry.id() == boundary) else {
                return Ok(None);
            };
            entries.into_iter().skip(at + 1).collect::<Vec<_>>()
        }
        None => entries,
    };
    let messages = entries.iter().rev().filter_map(|entry| match &**entry {
        SessionEntry::Message(message) => Some(Ok(message.message.clone())),
        _ => None,
    });
    let report = match delivered_in(messages)? {
        Some(report) => Some(report),
        None => report_in(&entries).filter(|text| !is_resubmit_note(text)),
    };
    Ok(with_todo_left(report, todo_left_in_entries(&entries).as_deref()))
}

/// The report in `session`: the newest assistant message whose first line opens `READY`,
/// `ROUTINE` or `BLOCKED`, or the newest yield `report` (or assistant text) that carries an
/// acceptance receipt. `None` when the branch has neither. A later note does not win. An accepted
/// yield with no argument whose submitted text opens a report, in any letter case or after `**`, is
/// newer than every older report: that text is the report.
pub fn delivered_report(session: &SessionManager) -> anyhow::Result<Option<String>> {
    delivered_in(session.branch_messages_newest_first())
}

/// The transcript reply a lane row's report `line` points at. The row keeps only the first non-blank line,
/// passed through `clip`, so the whole text is the transcript's: the newest reply opening with that line.
/// `None` for no line, no such reply, or a branch with any `yield` call or result (a yield seat's report is
/// read by `delivered_report`). The stop's `todo-left` lines go under the reply.
pub fn row_report(
    session: &SessionManager,
    line: Option<&str>,
    clip: fn(&str) -> String,
) -> anyhow::Result<Option<String>> {
    let Some(line) = line.filter(|line| !line.is_empty()) else {
        return Ok(None);
    };
    match row_in(session.branch_messages_newest_first(), line, clip)? {
        Some(reply) => Ok(with_todo_left(Some(reply), todo_left(session)?.as_deref())),
        None => Ok(None),
    }
}

fn row_in(
    messages: impl Iterator<Item = anyhow::Result<Message>>,
    line: &str,
    clip: fn(&str) -> String,
) -> anyhow::Result<Option<String>> {
    let mut found = None;
    let mut cut_next = false;
    // The whole branch is read even after a match: an older `yield` still makes this a yield seat.
    for message in messages {
        let message = message?;
        if matches!(&message, Message::ToolResult(result) if result.tool_name == YIELD_TOOL) {
            return Ok(None);
        }
        let skip = cut_next;
        cut_next = is_stream_cut(&message);
        let Message::Assistant(reply) = message else {
            continue;
        };
        if newest_yield(&reply.content, |_| Some(String::new())).is_some() {
            return Ok(None);
        }
        if skip || found.is_some() {
            continue;
        }
        let text = assistant_text(&reply.content);
        if frank_fmt::text::first_nonblank_line(&text).is_some_and(|first| clip(first) == line) {
            found = Some(text);
        }
    }
    Ok(found)
}

/// The most bytes of one stopped reply that `StoppedReplies::notice` writes.
const STOPPED_MAX_BYTES: usize = 8192;

/// The replies stream rules stopped while one request was answered, which `frank -p`, `daemon send` and
/// `lane show --report` write to stderr. `push` takes each message of the request, oldest first.
#[derive(Clone, Default)]
pub struct StoppedReplies {
    /// The newest reply's text until its interrupt or a tool result comes: queued messages may be
    /// stored between the reply and the interrupt that says a rule stopped it.
    reply: Option<String>,
    /// Each stopped reply's rule and text, oldest first.
    stopped: Vec<(String, String)>,
}

impl StoppedReplies {
    pub fn push(&mut self, message: &Message) {
        match message {
            Message::Assistant(reply) => {
                let text = assistant_text(&reply.content);
                // A later reply that says a stopped one again has repeated it.
                self.stopped.retain(|(_, stopped)| !text.contains(stopped.trim_end()));
                self.reply = Some(text);
            }
            // What a rule stopped before a tool ran was narration in the middle of the run. A `yield`
            // only hands the report over, so it keeps them.
            Message::ToolResult(result) => {
                self.reply = None;
                if result.tool_name != YIELD_TOOL {
                    self.stopped.clear();
                }
            }
            _ => {
                if let Some(rule) = stream_cut_rule(message)
                    && let Some(text) = self.reply.take()
                    && !text.trim().is_empty()
                {
                    self.stopped.push((rule, text));
                }
            }
        }
    }

    /// Each stopped reply under a line naming its rule, cut to `STOPPED_MAX_BYTES`; `read` says how to
    /// read the whole of a cut one. A reply that `answer` holds word for word is left out.
    pub fn notice(&self, answer: &str, read: &str) -> String {
        self.stopped
            .iter()
            .map(|(rule, text)| (rule, text.trim_end()))
            .filter(|(_, text)| !answer.contains(text))
            .map(|(rule, text)| {
                let mut end = text.len().min(STOPPED_MAX_BYTES);
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                let more = match text.len() - end {
                    0 => String::new(),
                    cut => format!("\n[{cut} bytes cut; {read}]"),
                };
                format!("rule {rule} stopped this reply:\n{}{more}\n", &text[..end])
            })
            .collect()
    }
}

/// How `StoppedReplies::notice` says to read a whole reply of the session `target`, an id or a file.
pub fn show_session_hint(target: impl std::fmt::Display) -> String {
    format!("read the whole with `frank sessions show {target} --steps --full`")
}

/// The opening of the line a lane's run starts with after its last run left children or jobs
/// outstanding (`WAKE`, `frank-daemon`): a user message, but not a new request.
const WAKE_OPENING: &str = "This lane runs again after its last run ended with ";

/// The stopped replies on the way to `report`, a lane's report: those before the newest reply that is
/// that text or calls `yield`. An accepted `yield` ends a request, so a user message after it starts a
/// new list.
pub fn stopped_before_report(session: &SessionManager, report: &str) -> anyhow::Result<StoppedReplies> {
    // The reply holds the report without the `todo-left` lines `row_report` and `shown_report` put under it.
    let report = todo_left(session)?
        .and_then(|lines| report.strip_suffix(format!("\n\n{lines}").as_str()))
        .unwrap_or(report);
    let messages = session.branch_messages_newest_first().collect::<anyhow::Result<Vec<_>>>()?;
    let mut replies = StoppedReplies::default();
    let mut found = StoppedReplies::default();
    let mut yielded = false;
    for message in messages.iter().rev() {
        match message {
            Message::ToolResult(result) if result.tool_name == YIELD_TOOL && !result.is_error => yielded = true,
            Message::User(user) if yielded && !user_message_text(&user.content).starts_with(WAKE_OPENING) => {
                replies = StoppedReplies::default();
                yielded = false;
            }
            _ => {}
        }
        replies.push(message);
        if let Message::Assistant(reply) = message
            && (assistant_text(&reply.content) == report
                || newest_yield(&reply.content, |_| Some(String::new())).is_some())
        {
            found = replies.clone();
        }
    }
    Ok(found)
}

/// `delivered_report` over the branch from its leaf down to, not including, the entry `boundary`: the
/// leaf a run started from. A `None` boundary reads the whole branch, as `delivered_report` does. A wake
/// note is a user message, so it does not end the read.
pub fn delivered_report_since(
    session: &SessionManager,
    boundary: Option<&str>,
) -> anyhow::Result<Option<String>> {
    delivered_in(messages_until(session, boundary))
}

/// The branch's messages newest first, stopping before the entry `boundary`. Walks parent links the
/// way `branch_messages_newest_first` does, and ends on a repeated id as that walk does.
fn messages_until<'a>(
    session: &'a SessionManager,
    boundary: Option<&'a str>,
) -> impl Iterator<Item = anyhow::Result<Message>> + 'a {
    let mut seen = HashSet::new();
    let mut current = session.leaf_id().map(str::to_owned);
    std::iter::from_fn(move || {
        loop {
            let id = current.take()?;
            if boundary == Some(id.as_str()) || !seen.insert(id.clone()) {
                return None;
            }
            let entry = match session.entry(&id) {
                Ok(Some(entry)) => entry,
                Ok(None) => return None,
                Err(error) => return Some(Err(error)),
            };
            current = entry.parent_id().map(str::to_owned);
            if let SessionEntry::Message(message) = &*entry {
                return Some(Ok(message.message.clone()));
            }
        }
    })
}

fn delivered_in(
    messages: impl Iterator<Item = anyhow::Result<Message>>,
) -> anyhow::Result<Option<String>> {
    let mut receipt = None;
    let mut receipt_at = None;
    let mut yield_text = None;
    let mut yield_at = None;
    let mut counter = 0usize;
    let mut cut_next = false;
    // A refused yield's result is read before the reply that made the call; that reply is not a report.
    let mut refused = false;
    // The text an accepted yield's result holds, for the reply that made the call, read next.
    let mut submitted = None;
    let mut opener: Option<(String, usize)> = None;
    for message in messages {
        let message = message?;
        // A stream-rule cut's interrupt follows the reply it cut, so in this newest-first walk it is
        // read first: the cut reply behind it counts as nothing, not the lane's report.
        let cut = is_stream_cut(&message);
        if cut_next && matches!(message, Message::Assistant(_)) {
            cut_next = false;
            continue;
        }
        cut_next = cut;
        if let Message::ToolResult(result) = &message
            && result.is_error
            && result.tool_name == YIELD_TOOL
        {
            refused = true;
        }
        if let Message::ToolResult(result) = &message
            && !result.is_error
            && result.tool_name == YIELD_TOOL
        {
            submitted = frank_types::yield_report(&result.details);
        }
        // Only a marked yield returns here: its own result carries the report with the warning line the
        // assistant's arguments lack. A newer yield already read in this scan keeps the precedence below. A newer
        // receipt note does not, as it would not beat this yield's own opener either. Any other successful yield
        // keeps the newest-opener precedence below. The marker says the tool accepted the yield, so no opener is
        // re-checked here: the tool accepts spellings `opens_report` does not, `ready` and `**READY` among them.
        if let Message::ToolResult(result) = &message
            && !result.is_error
            && result.tool_name == YIELD_TOOL
            && result
                .details
                .as_ref()
                .and_then(|details| details.get("yield"))
                .is_some_and(|yielded| {
                    yielded.get("blocked_accepted_over").is_some()
                        || yielded.get("ready_accepted_over").is_some()
                })
            && yield_text.is_none()
            && let Some(report) = frank_types::yield_report(&result.details)
        {
            return Ok(Some(report));
        }
        let Message::Assistant(reply) = message else {
            continue;
        };
        let at = counter;
        counter += 1;
        let refused_reply = std::mem::take(&mut refused);
        let submitted = submitted.take();
        let yielded = yield_report(&reply.content);
        let text = assistant_text(&reply.content);
        let text = (!text.trim().is_empty()).then_some(text);
        // A bare yield carries no report argument, so the tool takes the reply's prose as its report and
        // refuses that prose. An ALREADY-FIXED prose is no report, as an ALREADY-FIXED argument is not.
        let offered = yielded.as_deref().or(text.as_deref());
        if refused_reply && offered.is_some_and(opens_already_fixed) {
            continue;
        }
        match first_opener(yielded.clone(), text.clone()) {
            Some(report) if !refused_reply => return Ok(Some(report)),
            found => opener = opener.or(found.map(|report| (report, at))),
        }
        // A bare yield has no argument to read: the text the tool accepted is on its result. A report it
        // opens was submitted after every older one, so none of those is shown in its place. A closing
        // note opens none and replaces nothing.
        if yield_text.is_none()
            && let Some(report) = submitted
            && opens_submitted_report(&report)
            && newest_yield(&reply.content, yield_args_text).is_none()
        {
            return Ok(Some(report));
        }
        // The newest yield with text is the lane's submitted result. It is returned below only
        // when it is newer than a receipt found in an older message (lane-example: an older
        // narration's receipts outranked a well-formed PASS envelope); within its own message the
        // old precedence holds, so a reviewer's receipt-carrying prose still wins.
        if yield_text.is_none() {
            let text = newest_yield(&reply.content, yield_args_text)
                .or_else(|| cut_yield_text(&reply.content))
                .filter(|report| !report.trim().is_empty());
            if text.is_some() {
                yield_at = Some(at);
                yield_text = text;
            }
        }
        if receipt.is_none() {
            let found = yielded
                .filter(|report| carries_receipts(report))
                .or_else(|| yield_explanation(&reply.content))
                .or_else(|| text.filter(|text| carries_receipts(text)));
            if found.is_some() {
                receipt_at = Some(at);
                receipt = found;
            }
        }
    }
    if let (Some(text), Some(at)) = (&yield_text, yield_at)
        && (receipt_at.is_some_and(|older| at < older) || opener.as_ref().is_some_and(|(_, o)| at < *o))
    {
        return Ok(Some(text.clone()));
    }
    Ok(opener.map(|(report, _)| report).or(receipt))
}

const RULE_VIOLATION_LEAD: &str = r#"<system-interrupt reason="rule_violation""#;

/// Whether `message` is the interrupt a stream rule writes after it cuts a reply short (a
/// `work_without_tool_calls` interrupt shares the type but opens with its own tag, so it is not one).
fn is_stream_cut(message: &Message) -> bool {
    let Message::Custom(custom) = message else {
        return false;
    };
    custom.custom_type == frank_types::RULE_INTERRUPT_TYPE
        && user_message_text(&custom.content).starts_with(RULE_VIOLATION_LEAD)
}

/// The name of the rule whose interrupt `message` is, when it cut the reply before it.
fn stream_cut_rule(message: &Message) -> Option<String> {
    let Message::Custom(custom) = message else {
        return None;
    };
    if !is_stream_cut(message) {
        return None;
    }
    let text = user_message_text(&custom.content);
    let name = text.split_once(" rule=\"")?.1.split_once('"')?.0;
    Some(name.to_owned())
}

/// Whether `text` is the closing note a lane writes when it says it will resubmit its report.
/// A mention of the word in other prose ("no need to resubmit") is not one.
pub fn is_resubmit_note(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("i'll resubmit") || lower.contains("i will resubmit")
}

/// The text of one yield call's arguments: `frank_types::yield_report`, then the payload's fields through
/// `frank_types::yield_payload_text`, so an explanation-only reviewer yield stays prose.
fn yield_args_text(arguments: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let args = Some(serde_json::Value::Object(arguments.clone()));
    frank_types::yield_report(&args).or_else(|| frank_types::yield_payload_text(&args))
}

/// The newest `yield` call in this reply, read by `read`.
fn newest_yield(
    content: &[AssistantContent],
    read: impl Fn(&serde_json::Map<String, serde_json::Value>) -> Option<String>,
) -> Option<String> {
    content.iter().rev().find_map(|block| {
        let AssistantContent::ToolCall(call) = block else {
            return None;
        };
        if call.name != "yield" {
            return None;
        }
        read(&call.arguments)
    })
}

/// The raw text of the newest `yield` call whose arguments did not parse: the text that arrived, kept
/// after the mark on its `arguments_error`. The text is followed by the name of the file that keeps it
/// in the lane's folder.
fn cut_yield_text(content: &[AssistantContent]) -> Option<String> {
    content.iter().rev().find_map(|block| match block {
        AssistantContent::ToolCall(call) if call.name == YIELD_TOOL => call
            .arguments_error
            .as_deref()
            .and_then(|error| frank_ai::wire::split_raw_arguments(error).1)
            .map(|raw| {
                format!(
                    "{raw}\n\n(kept at {} in this lane's folder)",
                    frank_ai::wire::refused_yield_file_name(&call.id)
                )
            }),
        _ => None,
    })
}

/// The report of the newest `yield` call in this reply, read as `frank_types::yield_report` reads it.
fn yield_report(content: &[AssistantContent]) -> Option<String> {
    newest_yield(content, |arguments| {
        frank_types::yield_report(&Some(serde_json::Value::Object(arguments.clone())))
    })
}

/// The `explanation` of the newest `yield` call, when it has no `report`: a reviewer seat's verdict stays there.
fn yield_explanation(content: &[AssistantContent]) -> Option<String> {
    content.iter().rev().find_map(|block| {
        let AssistantContent::ToolCall(call) = block else {
            return None;
        };
        if call.name != "yield" {
            return None;
        }
        if call
            .arguments
            .get("report")
            .and_then(|report| report.as_str())
            .is_some_and(|text| !text.trim().is_empty())
        {
            return None;
        }
        call.arguments
            .get("explanation")
            .and_then(|text| text.as_str())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    })
}

/// How many bytes the report scan reads from the tail of a plain transcript before widening, and the
/// largest window it tries before falling back to the whole-file parse.
const REPORT_WINDOW_START: u64 = 16 * 1024;
const REPORT_WINDOW_MAX: u64 = 1024 * 1024;

/// The plain current-version transcript to scan line by line, with its byte length, or `None` when
/// the caller must use the whole-file `SessionManager` open: compressed, a legacy or non-current
/// header, a missing or non-regular file.
fn plain_transcript(path: &Path) -> Option<(std::path::PathBuf, u64)> {
    // Queued writer lines must land before a direct read, so the tail window and header check see them.
    super::store::flush_transcript_writer();
    // A FIFO or device must not be opened here: the whole-file open rejects it before reading.
    if std::fs::metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return None;
    }
    let resolved = super::store_caps::resolve_transcript(path)?;
    if resolved.extension().is_some_and(|extension| extension == "zst") {
        return None;
    }
    let meta = std::fs::metadata(&resolved).ok()?;
    if !meta.is_file() || !current_header(&resolved) {
        return None;
    }
    Some((resolved, meta.len()))
}

/// The lane's report: the `report` of the newest `yield` call in the transcript at `path`, else the
/// last assistant message's text.
pub fn report_of(path: &Path) -> Option<String> {
    if let Some(report) = report_of_tail(path) {
        return report;
    }
    report_of_whole(path)
}

/// `report_of` over the whole transcript through `SessionManager`.
fn report_of_whole(path: &Path) -> Option<String> {
    let manager = SessionManager::open_read_only(path).ok()?;
    report_in(&manager.entries().ok()?)
}

/// `report_of` from a tail window of a plain current-version transcript: `Some(report)` when the
/// window decides it, `None` when the caller must fall back to the whole-file parse. A compressed
/// transcript, or one whose first line is not the current session header, always falls back.
fn report_of_tail(path: &Path) -> Option<Option<String>> {
    let (resolved, len) = plain_transcript(path)?;
    if len == 0 {
        return None;
    }
    let mut window = REPORT_WINDOW_START;
    loop {
        let start = len.saturating_sub(window);
        let entries = window_entries(&resolved, start, len)?;
        match scan_report(entries.iter().rev()) {
            ReportScan::Yield(report) => return Some(report),
            ReportScan::LastText(report) if start == 0 => return Some(report),
            ReportScan::LastText(_) => {}
        }
        if start == 0 || window >= REPORT_WINDOW_MAX {
            return None;
        }
        window = (window * 2).min(REPORT_WINDOW_MAX);
    }
}

/// Whether the first non-blank line of `path` is the current-version session header
/// `open_read_only` requires; a legacy file is migrated by the whole-file parse instead.
fn current_header(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        if !matches!(std::io::BufRead::read_line(&mut reader, &mut line), Ok(read) if read > 0) {
            return false;
        }
        let text = line.trim_end_matches(['\n', '\r']);
        if text.trim().is_empty() {
            continue;
        }
        return serde_json::from_str::<SessionHeader>(text)
            .ok()
            .is_some_and(|header| {
                header.kind == "session"
                    && header.version == Some(CURRENT_SESSION_VERSION)
            });
    }
}

/// The raw JSON tag `SessionEntry::BriefAmend` serializes as (`entries.rs`: enum tag `type`,
/// `rename_all = "snake_case"`).
const BRIEF_AMEND_TAG: &str = "\"brief_amend\"";

/// The transcript's original brief, as `SessionManager::original_brief` reads it: the first user
/// message, with every `brief_amend` whose `before` matches applied in order. A plain current-version
/// transcript is scanned line by line, parsing only lines up to that first user message and then only
/// lines carrying the brief-amend tag; a compressed or legacy file falls back to `SessionManager`.
pub fn brief_of(path: &Path) -> Option<String> {
    match brief_of_plain(path) {
        Some(brief) => brief,
        None => SessionManager::open_read_only(path)
            .ok()
            .and_then(|session| session.original_brief().ok().flatten()),
    }
}

/// `brief_of` over a plain current-version transcript, or `None` when the whole-file open must run.
fn brief_of_plain(path: &Path) -> Option<Option<String>> {
    let (resolved, _) = plain_transcript(path)?;
    let file = std::fs::File::open(&resolved).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let mut line = String::new();
    let mut header_seen = false;
    let mut brief: Option<String> = None;
    loop {
        line.clear();
        match std::io::BufRead::read_line(&mut reader, &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return None,
        }
        if line.trim().is_empty() {
            continue;
        }
        if !header_seen {
            header_seen = true;
            continue;
        }
        let text = line.trim_end_matches(['\n', '\r']);
        if brief.is_none() {
            if let Some(SessionEntry::Message(message)) = parse_entry_line(text) {
                if let Message::User(user) = &message.message {
                    brief = Some(first_user_text(&user.content));
                }
            }
        } else if text.contains(BRIEF_AMEND_TAG) {
            if let Some(SessionEntry::BriefAmend(amend)) = parse_entry_line(text) {
                if brief.as_deref() == Some(amend.before.as_str()) {
                    brief = Some(amend.after);
                }
            }
        }
    }
    Some(brief)
}

/// The text of a first user message as `original_brief` reads it: text blocks joined, image blocks skipped.
fn first_user_text(content: &frank_types::UserMessageContent) -> String {
    match content {
        frank_types::UserMessageContent::Text(text) => text.clone(),
        frank_types::UserMessageContent::Blocks(parts) => parts
            .iter()
            .filter_map(|part| match part {
                frank_types::UserContent::Text(text) => Some(text.text.as_str()),
                frank_types::UserContent::Image(_) => None,
            })
            .collect(),
    }
}

/// The entries of the complete lines in the last `len - start` bytes of `path`, oldest first. When
/// `start > 0` the window may open mid-line, so the partial first line is dropped.
fn window_entries(path: &Path, start: u64, len: u64) -> Option<Vec<SessionEntry>> {
    let mut file = std::fs::File::open(path).ok()?;
    file.seek(std::io::SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    (&mut file).take(len - start).read_to_end(&mut bytes).ok()?;
    let bytes: &[u8] = if start > 0 {
        match bytes.iter().position(|byte| *byte == b'\n') {
            Some(newline) => &bytes[newline + 1..],
            None => &[],
        }
    } else {
        &bytes
    };
    let mut entries = Vec::new();
    for segment in bytes.split_inclusive(|byte| *byte == b'\n') {
        let decoded = String::from_utf8_lossy(segment);
        let text = decoded.trim_end_matches(['\n', '\r']);
        if let Some(entry) = parse_entry_line(text) {
            entries.push(entry);
        }
    }
    Some(entries)
}

/// Where the newest-first report scan settled: on a `yield` call, which decides the report whatever
/// older entries hold, or on the newest assistant text after reading every entry it was given.
enum ReportScan {
    Yield(Option<String>),
    LastText(Option<String>),
}

fn scan_report<'a>(entries: impl Iterator<Item = &'a SessionEntry>) -> ReportScan {
    let mut last_text = None;
    let mut cut_next = false;
    for entry in entries {
        let SessionEntry::Message(message) = entry else {
            continue;
        };
        // A stream-rule cut's interrupt follows the reply it cut, so in this newest-first walk it is
        // read first: the cut reply behind it counts as nothing, not the lane's report.
        let cut = is_stream_cut(&message.message);
        if cut_next && matches!(message.message, Message::Assistant(_)) {
            cut_next = false;
            continue;
        }
        cut_next = cut;
        let Message::Assistant(reply) = &message.message else {
            continue;
        };
        if last_text.is_none() {
            let text = assistant_text(&reply.content);
            if !text.trim().is_empty() {
                last_text = Some(if opens_with_tool_markup(&text) {
                    UNPARSED_MARKUP.to_owned()
                } else {
                    text
                });
            }
        }
        let yielded = reply.content.iter().rev().find_map(|block| match block {
            AssistantContent::ToolCall(call) if call.name == "yield" => Some(
                call.arguments
                    .get("report")
                    .and_then(|report| report.as_str())
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
                    .or_else(|| yield_args_text(&call.arguments))
                    .or_else(|| cut_yield_text(std::slice::from_ref(block))),
            ),
            _ => None,
        });
        if let Some(report) = yielded {
            return ReportScan::Yield(report.or(last_text));
        }
    }
    ReportScan::LastText(last_text)
}

/// `report_of` over the entries of a session the caller has already read.
pub fn report_in(entries: &[Cow<'_, SessionEntry>]) -> Option<String> {
    match scan_report(entries.iter().rev().map(|entry| &**entry)) {
        ReportScan::Yield(report) | ReportScan::LastText(report) => report,
    }
}

const UNPARSED_MARKUP: &str =
    "UNPARSED TOOL MARKUP: the lane typed its tool call as text (DSML) and never called the tool";

/// Whether `text` opens with a DSML tool call written as text. A report quoting markup after its prose is not one.
fn opens_with_tool_markup(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("<｜DSML｜") || text.starts_with("<|DSML|")
}

/// An acceptance receipt: a backticked span of more than one word, as `check-receipts.py` counts one.
fn carries_receipts(text: &str) -> bool {
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('`') else {
            return false;
        };
        let span = &rest[..end];
        rest = &rest[end + 1..];
        if span.split_whitespace().nth(1).is_some() {
            return true;
        }
    }
    false
}
