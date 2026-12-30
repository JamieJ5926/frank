//! A settled child as the transcript draws it. The model reads the `<task-result>` envelope; the
//! chat draws the same facts as a card: a heading from the `taskResultHeading` theme key, then the
//! child's output.
//!
//! This module owns both halves of a delivered batch: `delivery_text` writes the `<system-notice>`
//! the runtime sends a parent, and `Delivery::parse` reads it back for the transcript.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use frank_types::{CustomMessage, JsonObject};
use frank_fmt::text::first_nonblank_line;
use globset::Glob;
use serde_json::Value;

use frank_archive::child_ledger::ChildEntry;
use frank_session::session::lane_report::report_of;
use frank_session::session::store::SessionManager;

use frank_tool_api::api::{CardBody, LaneRow, LaneStatus};
use frank_lanes::children::{ChildId, ChildResult, ChildStatus};
use frank_theme::chat_theme::Look;

use super::DEFAULT_AGENT;
use super::brief_check;
use super::child::TaskDetails;
use super::completion_text;
use super::envelope::report_pointer;
use super::label::json_label;
use super::progress::{display_word, fill};
use super::tail;

/// The wrapper a batch of settled children reaches its parent in.
const NOTICE_OPEN: &str = "<system-notice>";
const NOTICE_CLOSE: &str = "</system-notice>";
/// The wrapper a stop-time todo reminder is sent in (todo_reminder.rs); the chat draws its body as a notice too.
const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";
/// The line naming the job that carries one child's envelope, inside a batch of several.
const JOB_MARK: &str = "── Job ";
const JOB_END: &str = " ──\n";
/// The envelope one child's facts sit in.
const RESULT_OPEN: &str = "<task-result ";
const RESULT_CLOSE: &str = "</task-result>";
/// The token that opens a child's report when the child is stuck and needs its parent.
const BLOCKED: &str = "BLOCKED";

/// One settled child's result: what the heading names and what the body shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultCard {
    pub id: String,
    pub agent: String,
    pub status: ChildStatus,
    /// Seconds with one decimal, as the envelope prints them.
    pub duration: String,
    pub output: String,
    /// The child's `yield` data as compact JSON.
    pub data: Option<String>,
}

impl ResultCard {
    fn of(result: &ChildResult) -> Self {
        Self {
            id: result.id.as_str().to_owned(),
            agent: result.agent.clone(),
            status: result.status,
            duration: format!("{:.1}", result.duration_ms as f64 / 1000.0),
            output: result.output.clone(),
            data: result
                .data
                .as_ref()
                .map(|data| serde_json::to_string(data).expect("a JSON value serializes")),
        }
    }

    /// Reads one `<task-result>` envelope back into its facts. `None` for any other text. The
    /// model-facing text is `task::completion_text`; this is its inverse for the transcript.
    fn parse(text: &str) -> Option<Self> {
        let rest = text.trim().strip_prefix("<task-result ")?;
        let (head, rest) = rest.split_once(">\n<output>\n")?;
        let body = rest.strip_suffix("\n</task-result>")?;
        let (body, _transcript) = split_tail(body, "\n<transcript>", "</transcript>");
        let (body, data) = split_tail(body, "\n<data>\n", "\n</data>");
        let output = body.strip_suffix("\n</output>")?;
        let status = ChildStatus::from_word(attribute(head, "status")?)?;
        Some(Self {
            id: attribute(head, "id")?.to_owned(),
            agent: attribute(head, "agent")?.to_owned(),
            status,
            duration: attribute(head, "duration")?
                .trim_end_matches('s')
                .to_owned(),
            output: output.to_owned(),
            data: data.map(str::to_owned),
        })
    }

    /// The card at the front of `text` and the text after it: the shortest run from the opening
    /// tag to a `</task-result>` that reads back whole, so output that prints the closing tag
    /// does not cut its own envelope short.
    fn read(text: &str) -> Option<(Self, &str)> {
        if !text.starts_with(RESULT_OPEN) {
            return None;
        }
        let mut from = RESULT_OPEN.len();
        while let Some(at) = text[from..].find(RESULT_CLOSE) {
            let end = from + at + RESULT_CLOSE.len();
            if let Some(card) = Self::parse(&text[..end]) {
                return Some((card, &text[end..]));
            }
            from = end;
        }
        None
    }

    /// The status word the heading and the message card's badge draw, from the theme's status words.
    pub fn status_word<'a>(&self, look: &'a Look) -> &'a str {
        display_word(self.status, look)
    }

    /// The heading line, from the theme's template and status words.
    pub fn heading(&self, look: &Look) -> String {
        fill(
            &look.task_result_heading,
            &[
                ("id", self.id.as_str()),
                ("agent", self.agent.as_str()),
                ("status", self.status_word(look)),
                ("duration", self.duration.as_str()),
            ],
        )
    }

    /// The output, then the data block when the child yielded one.
    pub fn detail(&self) -> String {
        let output = if self.output.is_empty() && self.data.is_none() {
            "(no output)"
        } else {
            self.output.as_str()
        };
        match &self.data {
            Some(data) if self.output.is_empty() => format!("data: {data}"),
            Some(data) => format!("{output}\n\ndata: {data}"),
            None => output.to_owned(),
        }
    }

    pub fn succeeded(&self) -> bool {
        self.status == ChildStatus::Completed
    }
}

/// A delivered batch: the header line the transcript draws as a notice, and one card per job the
/// message carried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub notice: Option<String>,
    pub cards: Vec<ResultCard>,
}

impl Delivery {
    /// Reads the message `delivery_text` writes back into its notice and cards. `None` for any
    /// other text, and for a batch holding an envelope that does not read back whole, so a torn
    /// batch never draws part of itself.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let body = match text.strip_prefix(NOTICE_OPEN) {
            Some(rest) => rest.strip_suffix(NOTICE_CLOSE)?,
            None => text,
        };
        let first = body.find(RESULT_OPEN)?;
        let header = body[..first].rfind(JOB_MARK).unwrap_or(first);
        let notice = match body[..header].trim() {
            "" => None,
            header => Some(header.to_owned()),
        };
        let mut cards = Vec::new();
        let mut rest = &body[first..];
        loop {
            let (card, tail) = ResultCard::read(rest)?;
            cards.push(card);
            rest = match tail.find(RESULT_OPEN) {
                Some(at) => &tail[at..],
                None if tail.trim().is_empty() => break,
                None => return None,
            };
        }
        Some(Self { notice, cards })
    }
}

/// The first non-empty line of a settled child's output when it is a BLOCKED report: the token alone,
/// or followed by whitespace. The notice's header is this line.
fn blocked_line(output: &str) -> Option<&str> {
    let line = first_nonblank_line(output)?;
    let rest = line.strip_prefix(BLOCKED)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(line)
}

/// The ids a delivery text carries, read from the whole `<task-result>` envelopes in it, in order.
/// Both the one-child shape (no `── Job <id> ──` header) and the multi-child batch parse, and a
/// header quoted inside a child's output never counts.
pub fn job_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(RESULT_OPEN) {
        match ResultCard::read(&rest[at..]) {
            Some((card, after)) => {
                ids.push(card.id);
                rest = after;
            }
            None => rest = &rest[at + RESULT_OPEN.len()..],
        }
    }
    ids
}

/// The message a settled batch reaches its parent as, shaped by the reference implementation's
/// `prompts/tools/async-result.md`: a header naming the batch, then one `── Job <id> ──` block per
/// child in completion order. Each block carries the child's status, duration and a pointer to
/// its full report (`read agent://<id>`), not the report body itself.
/// One turn reads the whole batch, where a message per child costs a turn per child.
/// `Delivery::parse` reads it back.
pub fn delivery_text(settled: &[(ChildId, ChildResult)]) -> String {
    let mut text = String::from(NOTICE_OPEN);
    text.push('\n');
    if settled.len() > 1 {
        if settled
            .iter()
            .any(|(_, result)| blocked_line(&result.output).is_some())
        {
            text.push_str(&format!(
                "{BLOCKED} {} background jobs have settled. Resume your work using the results below.\n\n",
                settled.len()
            ));
        } else {
            text.push_str(&format!(
                "{} background jobs have completed. Resume your work using the results below.\n\n",
                settled.len()
            ));
        }
        for (id, result) in settled {
            text.push_str(&job_block(id.as_str(), result));
        }
    } else if let Some((id, result)) = settled.first() {
        match blocked_line(&result.output) {
            Some(line) => text.push_str(&format!("{line}\n")),
            None => text.push_str(&format!(
                "Background job {} has completed. Resume your work using the result below.\n",
                id.as_str()
            )),
        }
        text.push_str(&completion_text(result));
    }
    text.push_str(NOTICE_CLOSE);
    text
}

/// The most bytes of a report a card holds.
const CARD_REPORT_BYTES: usize = 64 * 1024;

/// The byte count in `text` when it is the pointer child `id`'s delivery holds in place of its report.
pub fn pointed_bytes(id: &str, text: &str) -> Option<usize> {
    let bytes = text.split_once(' ')?.0.parse().ok()?;
    (text == report_pointer(bytes, id)).then_some(bytes)
}

/// The report a delivery's pointer of `bytes` bytes stands for, read from the session file `entry`
/// names. It is for the chat's card only: no model-facing text carries it. A child that did not
/// complete has its error first, as its result does. The delivered text can also hold lines Frank
/// added, so the report may be shorter than `bytes`; a longer one is not the pointer's. `None` for that,
/// when the session file is gone, and for a child started more than once: its runs share the session
/// file and a card names none of them, so another run's report could pass for its own.
pub fn delivered_report(entry: &ChildEntry, bytes: usize) -> Option<String> {
    entry.duration_ms?;
    if entry.starts > 1 {
        return None;
    }
    let report = entry
        .transcript
        .as_deref()
        .and_then(report_of)
        .filter(|text| !text.trim().is_empty());
    let error = entry.error.as_deref().filter(|error| !error.is_empty());
    let mut text = match (error, report) {
        (None, report) => report?,
        (Some(error), Some(report)) if error.len() + 2 + report.len() <= bytes => {
            format!("{error}\n\n{report}")
        }
        (Some(error), _) => error.to_owned(),
    };
    if text.len() > bytes {
        return None;
    }
    if text.len() > CARD_REPORT_BYTES {
        let mut end = CARD_REPORT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let cut = text.len() - end;
        text.truncate(end);
        text.push_str(&format!(
            "\n\n[{cut} more bytes: `read agent://{}`]",
            entry.id
        ));
    }
    Some(text)
}

/// The text of a notice the chat draws as a notice row. It is sent as a `Custom` message, never a
/// user message, so the chat does not draw it as the user's own row (an earlier issue).
pub fn notice_text(body: &str) -> String {
    format!("{NOTICE_OPEN}\n{body}\n{NOTICE_CLOSE}")
}

/// The body of a notice `notice_text` wrapped, or of a todo reminder wrapped in `<system-reminder>`; text without a wrapper comes back unchanged.
pub fn notice_body(text: &str) -> &str {
    let trimmed = text.trim();
    for (open, close) in [(NOTICE_OPEN, NOTICE_CLOSE), (REMINDER_OPEN, REMINDER_CLOSE)] {
        if let Some(inner) = trimmed
            .strip_prefix(open)
            .and_then(|rest| rest.strip_suffix(close))
        {
            return inner.trim();
        }
    }
    text
}

/// The one line a round Frank starts on its own shows as. `None` for any other message.
pub fn round_line(custom: &CustomMessage) -> Option<&str> {
    if custom.custom_type != frank_types::ASK_ROUND_TYPE {
        return None;
    }
    custom.details.as_ref()?.get("line")?.as_str()
}

/// A rule interrupt a reply was cut for: the head lines the chat draws, and the rule body
/// behind them.
pub struct RuleInterrupt<'a> {
    pub head: String,
    /// The head without the text the rule matched, which can be the whole reply.
    pub short: String,
    pub body: &'a str,
}

/// The rule interrupt `text` is, when it is one: the stored `<system-interrupt>` a rule violation
/// sends the model. Any other text is not one.
pub fn rule_interrupt(text: &str) -> Option<RuleInterrupt<'_>> {
    let text = text.trim_start();
    if !text.starts_with("<system-interrupt") {
        return None;
    }
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let rule = attribute(first, "rule").unwrap_or_default();
    let short = format!("rule {rule} stopped the reply");
    let head = match rest.lines().find_map(|line| line.strip_prefix("Matched: ")) {
        Some(matched) => format!("{short} · matched {matched}"),
        None => short.clone(),
    };
    let body = match rest.rfind("</system-interrupt>") {
        Some(end) => &rest[..end],
        None => rest,
    };
    Some(RuleInterrupt {
        head,
        short,
        body: body.trim(),
    })
}

/// One job's block: the line naming it, then its envelope.
fn job_block(id: &str, result: &ChildResult) -> String {
    format!("{JOB_MARK}{id}{JOB_END}{}\n", completion_text(result))
}

/// The text before `open` and the text between `open` and `close`, when `body` ends with `close`
/// and holds `open`. The right-most `open` is the envelope's own, whatever the output printed.
fn split_tail<'a>(body: &'a str, open: &str, close: &str) -> (&'a str, Option<&'a str>) {
    let Some(inner) = body.strip_suffix(close) else {
        return (body, None);
    };
    match inner.rfind(open) {
        Some(at) => (&body[..at], Some(&inner[at + open.len()..])),
        None => (body, None),
    }
}

/// The value of `key="..."` in an envelope's opening tag.
fn attribute<'a>(head: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("{key}=\"");
    let start = if head.starts_with(&pattern) {
        0
    } else {
        head.find(&format!(" {pattern}"))? + 1
    };
    let tail = &head[start + pattern.len()..];
    Some(&tail[..tail.find('"')?])
}

/// The header a `task` card shows after its kind label: `spawn <name> (<seat>), …` for a spawn
/// call (the name is the item's explicit name, else its goal-derived label, else the seat, the
/// seat falling back to the default), `wait <child id>, …` for a wait call, `None` for any other
/// arguments.
pub fn card_args(args: &JsonObject) -> Option<String> {
    if let Some(tasks) = args
        .get("tasks")
        .and_then(Value::as_array)
        .filter(|tasks| !tasks.is_empty())
    {
        let items: Vec<String> = tasks
            .iter()
            .map(|item| {
                let agent = item
                    .get("agent")
                    .and_then(Value::as_str)
                    .unwrap_or(DEFAULT_AGENT);
                let name = json_label(item, agent);
                format!("{name} ({agent})")
            })
            .collect();
        return Some(format!("spawn {}", items.join(", ")));
    }
    let ids: Vec<&str> = args
        .get("wait")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    Some(format!("wait {}", ids.join(", ")))
}

/// Lifted from old Frank's `unescape_reported_text` (old Frank's `tool_render.rs:33`, removed in an earlier issue),
/// formatted to rustfmt; the logic is unchanged.
fn unescape_reported_text(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => output.push(' '),
                Some('r') => output.push(' '),
                Some('t') => output.push(' '),
                Some('\\') => output.push('\\'),
                Some(other) => {
                    output.push('\\');
                    output.push(other);
                }
                None => output.push('\\'),
            }
        } else {
            output.push(ch);
        }
    }
    output
}

/// Lifted from old Frank's `preview` (old Frank's `tool_render.rs:53`, removed in an earlier issue), unchanged.
fn preview(text: &str, max_columns: usize) -> String {
    let flat = unescape_reported_text(text).replace('\n', " ");
    let mut out: String = flat.chars().take(max_columns).collect();
    if flat.chars().count() > max_columns {
        out.push('…');
    }
    out
}

/// Lifted from old Frank's `strip_task_paths` (old Frank's `tool_render.rs:137`, removed in an earlier issue),
/// unchanged. It cuts the `cwd=` and `jsonl=` tails a lane payload carries.
fn strip_task_paths(text: &str) -> &str {
    let mut end = text.len();
    for marker in ["cwd=", "jsonl="] {
        if let Some(index) = text.find(marker).filter(|&index| {
            index == 0
                || text[..index]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace)
        }) {
            end = end.min(index);
        }
    }
    text[..end].trim_end()
}

/// Cut width of a lane's text, as old Frank's `flush_task_lane` uses it for a non-warning lane
/// (old Frank's `tool_render.rs:132`, removed in an earlier issue). Lifted as a literal: the donor has no theme
/// key for it.
pub(super) const LANE_TEXT_COLUMNS: usize = 69;

/// A child's elapsed time: `12s` under a minute, `1m 04s` from there, from the `taskElapsed*` keys.
fn elapsed_text(millis: u64, look: &Look) -> String {
    let seconds = millis / 1000;
    if seconds < 60 {
        fill(
            &look.task_elapsed_seconds,
            &[("seconds", seconds.to_string().as_str())],
        )
    } else {
        fill(
            &look.task_elapsed_minutes,
            &[
                ("minutes", (seconds / 60).to_string().as_str()),
                ("seconds", format!("{:02}", seconds % 60).as_str()),
            ],
        )
    }
}

/// A running child's touched files, and the ones outside its brief's `# Target`.
type Drift = (Vec<String>, Vec<String>);

thread_local! {
    /// The drift facts of each transcript read so far, with the file length they were read at. The
    /// card redraws on every progress tick, so this keeps one parse per transcript growth.
    static DRIFT: RefCell<HashMap<PathBuf, (u64, Drift)>> = RefCell::default();
}

/// A running child's live token count, in the task card's own token format.
fn tokens_text(tokens: u64, look: &Look) -> String {
    let count = frank_fmt::token_format::format_tokens(
        tokens,
        &frank_theme::chat_theme::task_token_format(look),
    );
    fill(&look.task_lane_tokens, &[("tokens", count.as_str())])
}

/// The files a child touched (`edit` and `write` paths, deduped in order) and the ones outside its
/// brief's `# Target`, read from its session file. `None` when the file cannot be read. The brief is
/// the launch brief with its amends applied (`SessionManager::original_brief`); no `# Target` means
/// nothing is outside.
fn drift_of(transcript: &Path) -> Option<Drift> {
    // The file length is the cache key: a transcript only grows, so an unchanged length means the
    // drift facts it was read at still hold, and a card redraw does not parse the file again.
    let len = std::fs::metadata(transcript).ok()?.len();
    if let Some((seen, drift)) = DRIFT.with(|cache| cache.borrow().get(transcript).cloned())
        && seen == len
    {
        return Some(drift);
    }
    let drift = read_drift(transcript)?;
    DRIFT.with(|cache| {
        cache
            .borrow_mut()
            .insert(transcript.to_owned(), (len, drift.clone()))
    });
    Some(drift)
}

/// The drift facts read from a transcript, uncached.
fn read_drift(transcript: &Path) -> Option<Drift> {
    let session = SessionManager::open_read_only(transcript).ok()?;
    let touched = tail::touched_paths(&session.entries().ok()?);
    // The launch brief with the parent's amends applied, so a `# Target` corrected mid-run is the one
    // the touched files are checked against, even after a compaction.
    let targets = session
        .original_brief()
        .ok()
        .flatten()
        .map(|brief| brief_check::target_paths(&brief))
        .unwrap_or_default();
    let outside = touched
        .iter()
        .filter(|path| !targets.iter().any(|target| inside(&target.path, path)))
        .filter(|_| !targets.is_empty())
        .cloned()
        .collect();
    Some((touched, outside))
}

/// Whether a touched `path` is inside the `target`: the target itself, a path under it as a directory,
/// or a match of it as a glob. An absolute touched path (the child's own worktree) also matches a
/// relative target by its tail. A relative path matches an absolute (`file://` or plain) target when the target
/// ends in the path or in one of the path's directories, so a directory target covers the writes under it.
/// A relative one never matches a relative target by tail, so `vendor/src/a.rs` is outside `src/a.rs`.
fn inside(target: &str, path: &str) -> bool {
    let path = path.strip_prefix("./").unwrap_or(path);
    if path == target
        || path.starts_with(&format!("{target}/"))
        || Glob::new(target).is_ok_and(|glob| glob.compile_matcher().is_match(path))
    {
        return true;
    }
    if path.starts_with('/') {
        return path.ends_with(&format!("/{target}")) || path.contains(&format!("/{target}/"));
    }
    // The checkout root is not recorded with a session, so a relative path matches an absolute target by its tail:
    // the target ends in the path itself, or in one of the path's directories.
    target.starts_with('/')
        && path
            .match_indices('/')
            .map(|(at, _)| &path[..at])
            .chain(std::iter::once(path))
            .any(|part| target.ends_with(&format!("/{part}")))
}

/// The line a running child's row carries after its elapsed time: its lane's last action word and
/// its live tokens, each left out when the daemon did not report it. Then, when the child has touched
/// files, their count, and the ones outside its brief's `# Target`. The drift facts are for the chat
/// card only; no model-facing text carries them.
fn running_facts(result: &ChildResult, look: &Look) -> Vec<String> {
    let action = result
        .action
        .as_deref()
        .filter(|word| !word.is_empty())
        .unwrap_or(look.task_running_word.as_str());
    let mut facts = vec![action.to_owned()];
    if let Some(tokens) = result.tokens {
        facts.push(tokens_text(tokens, look));
    }
    if let Some((touched, outside)) = result.transcript.as_deref().and_then(drift_of)
        && !touched.is_empty()
    {
        facts.push(format!("files {}", touched.len()));
        if !outside.is_empty() {
            facts.push(format!("outside Target: {}", outside.join(", ")));
        }
    }
    facts
}

/// The line a settled child's row carries after its elapsed time: its error when it carries one,
/// else its output, cut to a lane's width as old Frank cuts it.
fn settled_fact(result: &ChildResult) -> String {
    let text = result
        .error
        .as_deref()
        .filter(|error| !error.is_empty())
        .unwrap_or(result.output.as_str());
    preview(strip_task_paths(text), LANE_TEXT_COLUMNS)
}

/// One row per child of a `task` call: its name, its elapsed time and what it is doing, drawn by
/// the painter with a glyph for its state. A settled child shows its error or output where a
/// running one shows its action and tokens. The brief the child was launched with rides its row,
/// so the painter can draw it under the row when the transcript is expanded and a hint when not.
pub fn lane_rows(results: &[ChildResult], look: &Look) -> Vec<LaneRow> {
    results
        .iter()
        .map(|result| {
            let status = match result.status {
                ChildStatus::Running => LaneStatus::Running,
                ChildStatus::Completed => LaneStatus::Done,
                ChildStatus::Failed | ChildStatus::Budget => LaneStatus::Failed,
                ChildStatus::Cancelled => LaneStatus::Cancelled,
            };
            let name = result
                .name
                .as_deref()
                .filter(|name| !name.is_empty())
                .unwrap_or(result.id.as_str());
            let mut parts = vec![elapsed_text(result.duration_ms, look)];
            match status {
                LaneStatus::Running => parts.extend(running_facts(result, look)),
                LaneStatus::Done | LaneStatus::Failed | LaneStatus::Cancelled => {
                    parts.push(display_word(result.status, look).to_owned());
                    let fact = settled_fact(result);
                    if !fact.is_empty() {
                        parts.push(fact);
                    }
                }
            }
            // A child that never got a lane has no brief to show: expanding it shows the whole reason
            // the row's lead cuts to a lane's width.
            let unlaunched = never_launched(result);
            let shown = if unlaunched {
                result.error.as_deref()
            } else {
                result.brief.as_deref()
            };
            let brief: Vec<String> = shown
                .map(|text| text.lines().map(str::to_owned).collect())
                .unwrap_or_default();
            let hint = (!unlaunched && !brief.is_empty()).then(|| {
                fill(
                    &look.task_brief_hint,
                    &[("lines", brief.len().to_string().as_str())],
                )
            });
            LaneRow {
                status,
                elapsed_ms: result.duration_ms,
                name: name.to_owned(),
                lead: parts.join(&look.task_lane_separator),
                brief,
                hint,
                // The lane id when the child has one, else its own id: the same key the child
                // roster uses (`agent.lane`, else `agent.id`), so a click finds this row exactly.
                id: result
                    .lane
                    .clone()
                    .filter(|lane| !lane.is_empty())
                    .unwrap_or_else(|| result.id.as_str().to_owned()),
            }
        })
        .collect()
}

/// The body a `task` card shows while its children run, and after they settle: one row per child.
pub fn lane_body(results: &[ChildResult], look: &Look) -> CardBody {
    CardBody::Lanes(lane_rows(results, look))
}

/// Whether a child failed to start: it failed without ever getting a lane.
fn never_launched(result: &ChildResult) -> bool {
    result.status == ChildStatus::Failed && result.lane.is_none()
}

/// Whether `details` names a child that failed to start, so the call's card is a failed one once the
/// others settle.
pub fn has_unlaunched(details: Option<&Value>) -> bool {
    details
        .and_then(|details| serde_json::from_value::<TaskDetails>(details.clone()).ok())
        .is_some_and(|details| details.results.iter().any(never_launched))
}

/// Whether `details` still names a child that has not settled.
pub fn has_running(details: Option<&Value>) -> bool {
    details
        .and_then(|details| serde_json::from_value::<TaskDetails>(details.clone()).ok())
        .is_some_and(|details| {
            details
                .results
                .iter()
                .any(|result| result.status == ChildStatus::Running)
        })
}

/// The live body of a running `task` call, from the details its progress update carries. `None`
/// for details that are not a child list, so a caller can fall back to the update's text. The rows
/// carry no transcript path, so `transcripts` supplies each running child's path: the drift
/// facts of `running_facts` read it from the row.
pub fn live_body(
    details: Option<&Value>,
    look: &Look,
    transcripts: &[(usize, PathBuf)],
) -> Option<CardBody> {
    let mut details: TaskDetails = serde_json::from_value(details?.clone()).ok()?;
    for (index, path) in transcripts {
        if let Some(result) = details.results.get_mut(*index) {
            result.transcript = Some(path.clone());
        }
    }
    Some(lane_body(&details.results, look))
}

/// The names an item of a partly streamed `tasks` array has written so far: its own `name` when it
/// has one, else the seat its `agent` names. `brief` is the text it has streamed so far.
#[derive(Default)]
struct ItemNames {
    name: Option<String>,
    agent: Option<String>,
    brief: Option<String>,
}

impl ItemNames {
    fn listed(&self) -> Option<&str> {
        self.name.as_deref().or(self.agent.as_deref())
    }
}

/// What a partly streamed `task` call has written so far.
struct PartialArgs {
    /// One entry per item opened in its `tasks` array, in order.
    items: Vec<ItemNames>,
}

impl PartialArgs {
    /// The names readable so far, in item order. An item whose names have not streamed yet keeps its
    /// place out of the list, so a later name never lands on an earlier item's row.
    fn names(&self) -> Vec<&str> {
        self.items.iter().filter_map(ItemNames::listed).collect()
    }
}

/// The index just past the `[` that opens the array `key` names, when the text holds one. Only the
/// `task` tool writes `tasks` and `wait` as arrays, so this also says the call is a `task` call.
fn array_at(text: &str, key: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(at) = text[from..].find(key) {
        let after = from + at + key.len();
        let rest = text[after..].trim_start();
        if let Some(rest) = rest.strip_prefix(':').map(str::trim_start)
            && let Some(rest) = rest.strip_prefix('[')
        {
            return Some(text.len() - rest.len());
        }
        from = after;
    }
    None
}

/// Reads the items and their names out of a `tasks` array whose `[` was found at `from`, tolerantly:
/// the text may end anywhere, so a half-written item still counts and a half-written string is
/// simply not there yet. A string followed by `:` is a key, so a shape inside a brief is never read
/// as one.
fn scan_items(text: &str, from: usize) -> PartialArgs {
    let mut args = PartialArgs { items: Vec::new() };
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut opens_value = false;
    let mut last_sig = ' ';
    let mut current = String::new();
    let mut key: Option<String> = None;
    for (at, ch) in text[from..].char_indices() {
        if in_string {
            match ch {
                '\\' if !escaped => escaped = true,
                '"' if !escaped => {
                    in_string = false;
                    last_sig = '"';
                    let after = text[from + at + ch.len_utf8()..].trim_start();
                    if after.starts_with(':') {
                        if depth == 1 {
                            key = Some(current.clone());
                        }
                    } else if depth == 1
                        && let Some(item) = args.items.last_mut()
                    {
                        match key.as_deref() {
                            Some("name") => item.name = Some(current.clone()),
                            Some("agent") => item.agent = Some(current.clone()),
                            Some("task") => item.brief = Some(current.clone()),
                            _ => {}
                        }
                    }
                    current.clear();
                }
                _ if escaped => {
                    escaped = false;
                    match ch {
                        'n' => current.push('\n'),
                        't' => current.push('\t'),
                        'r' => {}
                        other => current.push(other),
                    }
                }
                _ => current.push(ch),
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                escaped = false;
                opens_value = last_sig == ':';
            }
            '{' => {
                depth += 1;
                if depth == 1 {
                    args.items.push(ItemNames::default());
                    key = None;
                }
            }
            '}' => depth = depth.saturating_sub(1),
            ']' if depth == 0 => break,
            _ => {}
        }
        if !ch.is_whitespace() {
            last_sig = ch;
        }
    }
    // A value still streaming shows what it has so far: a name as soon as one character of it has arrived,
    // a brief as it grows. An empty value is not yet a name, so the seat or the previous text stays.
    if in_string
        && opens_value
        && depth == 1
        && !current.is_empty()
        && let Some(item) = args.items.last_mut()
    {
        match key.as_deref() {
            Some("name") => item.name = Some(current.clone()),
            Some("agent") => item.agent = Some(current.clone()),
            Some("task") => item.brief = Some(current.clone()),
            _ => {}
        }
    }
    args
}

/// The pending card's body while a `task` call's arguments stream: the children found so far, by
/// name. `None` for arguments that are not a `task` call, which is how the chat learns a call is a
/// `task` call before the stream names its tool.
pub fn spawning_body(args: &str, look: &Look) -> Option<CardBody> {
    let items = match array_at(args, "\"tasks\"") {
        Some(from) => scan_items(args, from),
        None => {
            array_at(args, "\"wait\"")?;
            PartialArgs { items: Vec::new() }
        }
    };
    let names = items.names();
    let mut text = if names.is_empty() {
        look.task_spawning_unknown.clone()
    } else {
        fill(
            &look.task_spawning,
            &[
                ("count", items.items.len().to_string().as_str()),
                ("names", names.join(", ").as_str()),
            ],
        )
    };
    let briefs: Vec<&str> = items
        .items
        .iter()
        .filter_map(|item| item.brief.as_deref())
        .filter(|brief| !brief.is_empty())
        .collect();
    if !briefs.is_empty() {
        text.push('\n');
        text.push_str(&briefs.join("\n\n"));
    }
    Some(CardBody::Text(text))
}

/// The body a `task` card shows. A spawn result draws one lane row per child, running or not, and a
/// child the result gives `"lane": null` draws as failed with its reason. A
/// `task wait` result draws a heading and the output for each settled child; a partial one (mode
/// `any`, or a wait that returned before every child settled) also names the running children in a
/// `Still running:` line. `None` only for details that hold no result.
pub fn card_body(details: Option<&Value>, look: &Look) -> Option<CardBody> {
    let details = details?;
    if let Some(children) = details.get("children").and_then(Value::as_array) {
        let mut details: TaskDetails = serde_json::from_value(details.clone()).ok()?;
        let unlaunched: Vec<&str> = children
            .iter()
            .filter(|child| child.get("lane").is_some_and(Value::is_null))
            .filter_map(|child| child.get("id").and_then(Value::as_str))
            .collect();
        // A refused child's row already reads failed. One whose session row was never stored still
        // reads running, with a lane, and the spawn reports it as not started.
        for result in &mut details.results {
            if unlaunched.contains(&result.id.as_str()) {
                result.status = ChildStatus::Failed;
                result.lane = None;
                result
                    .error
                    .get_or_insert_with(|| "did not launch".to_owned());
            }
        }
        return Some(lane_body(&details.results, look));
    }
    let details: TaskDetails = serde_json::from_value(details.clone()).ok()?;
    if details.results.is_empty() {
        return None;
    }
    let mut blocks: Vec<String> = details
        .results
        .iter()
        .map(|result| {
            let card = ResultCard::of(result);
            format!("{}\n{}", card.heading(look), card.detail())
        })
        .collect();
    if !details.running.is_empty() {
        blocks.push(format!("Still running: {}.", details.running.join(", ")));
    }
    Some(CardBody::Text(blocks.join("\n\n")))
}

