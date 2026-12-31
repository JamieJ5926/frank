use frank_types::CustomMessage;
use frank_types::handover::{self, Piece, RoundRun};
use serde::Deserialize;
use std::borrow::Cow;

use frank_chat_remote::remote::Rejoin;
use frank_tui_chat::chat::model::script_notice_body;
use frank_tui_chat::chat::note::{advisor_card, note_card};

use super::input::take_first;
use super::stream::{NOTE_SEPARATOR, Outcome, painter_body, result_entries, tool_outcome};
use super::turn_usage::{TurnSums, record_reply};
use super::*;
pub(super) mod rules_card;
/// Settles the pending card of call `id` in `rows`, for a live result and a replay alike. A card a
/// reply already settled as aborted or failed keeps its status when a late result arrives. Returns
/// the settled row, `None` when no pending card matched.
pub(super) fn settle_card(rows: &mut [Entry], id: &str, outcome: Outcome) -> Option<usize> {
    let index = rows.iter().rposition(|entry| {
        matches!(entry, Entry::Tool(card) if card.id == id && card.status == ToolStatus::Pending)
    })?;
    if let Entry::Tool(card) = &mut rows[index] {
        card.status = outcome.status;
        card.body = outcome.body;
        if let Some(header) = outcome.header {
            card.args = header;
        }
        let call_note = std::mem::take(&mut card.note);
        card.note = [outcome.note.unwrap_or_default(), call_note]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(NOTE_SEPARATOR);
    }
    Some(index)
}

/// Settles the newest pending `ask` card that an answer message names: `text` starts with
/// `ANSWER_PREFIX`, then the call id, `:`, and the answer. Other texts change nothing. Returns the
/// settled row's index.
pub(super) fn settle_open_ask(rows: &mut [Entry], text: &str) -> Option<usize> {
    let rest = text.strip_prefix(frank_tools_lanes::tools::ask::ANSWER_PREFIX)?;
    let (id, answer) = rest.split_once(':')?;
    let answer = answer.strip_prefix(' ').unwrap_or(answer);
    let index = rows.iter().rposition(|entry| {
        matches!(entry, Entry::Tool(card) if card.id == id && card.status == ToolStatus::Pending)
    })?;
    if let Entry::Tool(card) = &mut rows[index] {
        card.status = ToolStatus::Ok;
        card.body = CardBody::Text(answer.to_owned());
    }
    Some(index)
}

/// Adds a failed request's row. When the run's newest row is an error with the same text, and only
/// user messages and messages between agents came after it, that row's count goes up and it moves to
/// the end.
pub(super) fn error_row(rows: &mut Rows, text: String) {
    let run = rows
        .iter()
        .rposition(|entry| !matches!(entry, Entry::User { .. } | Entry::AgentNotes(_)));
    if let Some(index) = run
        && let Entry::Error { text: last, count } = &rows[index]
        && *last == text
    {
        let count = *count + 1;
        rows.remove(index);
        rows.push(Entry::Error { text, count });
        return;
    }
    rows.push(Entry::Error { text, count: 1 });
}

/// The current time as `HH:MM:SS` on the clock of `zone`.
pub fn clock_hms(zone: TimestampZone) -> String {
    hms(zone, Utc::now())
}

/// `at` as `HH:MM:SS` on the clock of `zone`.
/// `millis` as `HH:MM:SS` on `zone`'s clock, the label `time_at` draws, without the chat's state.
pub(super) fn time_label(zone: TimestampZone, millis: u64) -> String {
    let at = i64::try_from(millis)
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .unwrap_or_else(Utc::now);
    hms(zone, at)
}

pub(super) fn hms(zone: TimestampZone, at: DateTime<Utc>) -> String {
    match zone {
        TimestampZone::Local => at
            .with_timezone(&chrono::Local)
            .format("%H:%M:%S")
            .to_string(),
        TimestampZone::Utc => at.format("%H:%M:%S").to_string(),
    }
}

/// `at` as `HH:MM` on the clock of `zone`, the turn footer's clock.
pub(super) fn hm(zone: TimestampZone, at: DateTime<Utc>) -> String {
    match zone {
        TimestampZone::Local => at.with_timezone(&chrono::Local).format("%H:%M").to_string(),
        TimestampZone::Utc => at.format("%H:%M").to_string(),
    }
}

pub(super) fn output_text(content: &[UserContent]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            UserContent::Text(text) => Some(text.text.as_str()),
            UserContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `output_text` as a card shows it: each part loses the tags of its untrusted block.
pub(super) fn shown_text(content: &[UserContent]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            UserContent::Text(text) => Some(
                frank_tool_api::card::without_untrusted_tags(&text.text)
                    .map_or(Cow::Borrowed(text.text.as_str()), Cow::Owned),
            ),
            UserContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn user_text(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => frank_runtime::without_recall_block(text).to_owned(),
        UserMessageContent::Blocks(blocks) => frank_runtime::without_recall_block(&output_text(blocks)).to_owned(),
    }
}

/// The images a user message carries, in order.
fn user_images(content: &UserMessageContent) -> Vec<frank_types::ImageContent> {
    match content {
        UserMessageContent::Text(_) => Vec::new(),
        UserMessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                UserContent::Image(image) => Some(image.clone()),
                UserContent::Text(_) => None,
            })
            .collect(),
    }
}

/// The entry a rule interrupt draws as, from its text: a note titled with the rule, whose body is
/// the text the rule matched and then the rule body.
fn rule_entry(text: &str) -> Option<Entry> {
    let interrupt = frank_tools_lanes::tools::task::card::rule_interrupt(text)?;
    let matched = interrupt
        .head
        .strip_prefix(interrupt.short.as_str())
        .and_then(|rest| rest.strip_prefix(" · "));
    let body = match matched {
        Some(matched) => format!("{matched}\n{}", interrupt.body),
        None => interrupt.body.to_owned(),
    };
    Some(Entry::Note(note_card(
        &capitalised(&interrupt.short),
        &body,
    )))
}

/// The entry a custom message of the rule-interrupt type draws as; any other custom message is `None`.
/// This card is the one card of the stop: the Rules card folds it for the side panel and leaves it out
/// of the chat. `rules_card::number_stops` counts a repeated rule into the title.
fn custom_rule_entry(custom: &CustomMessage) -> Option<Entry> {
    if custom.custom_type != frank_types::RULE_INTERRUPT_TYPE {
        return None;
    }
    let mut entry = rule_entry(&user_text(&custom.content))?;
    if let Some(rule) = rules_card::rule_of(custom)
        && let Entry::Note(card) = &mut entry
    {
        card.id = format!("{}{rule}", rules_card::STOP_ID);
    }
    Some(entry)
}

/// The entry an advisor note draws as: a card of the note's items, titled by how many there are.
/// `None` unless the custom message is an advisor note with a non-empty body. A note with `RULE:` lines
/// never gets here: `rules_card::fold_advisor` takes it first.
fn advisor_entry(custom: &CustomMessage) -> Option<Entry> {
    if custom.custom_type != frank_types::ADVISOR_TYPE {
        return None;
    }
    let body = custom.advisor_body()?;
    (!body.trim().is_empty()).then(|| Entry::Note(advisor_card(body)))
}

/// What a row of a reply's content shows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunKind {
    Text,
    Thinking,
    Handover,
}

/// The kind and text of a row a reply's content draws, `None` for any other row.
fn run_part(entry: &Entry) -> Option<(RunKind, &str)> {
    match entry {
        Entry::Assistant { text, .. } => Some((RunKind::Text, text.as_str())),
        Entry::Thinking { text, .. } => Some((RunKind::Thinking, text.as_str())),
        Entry::Handover { full, .. } => Some((RunKind::Handover, full.as_str())),
        _ => None,
    }
}

/// Whether a reply draws rows like `entry`: its content, or the card of a tool call.
pub(super) fn is_reply_row(entry: &Entry) -> bool {
    run_part(entry).is_some() || matches!(entry, Entry::Tool(_))
}

/// The rows a reply's text draws as: each text piece is an assistant row and a hand-over block a
/// `Handover` row. While `writing`, the last text piece is still streaming, and a tail that may still
/// become a block is left out, or drawn as the one row a block being written keeps.
pub(super) fn text_rows(text: &str, writing: bool, time: &str) -> Vec<Entry> {
    let pieces = handover::pieces(text, writing);
    let last = pieces.len().saturating_sub(1);
    pieces
        .into_iter()
        .enumerate()
        .map(|(index, piece)| match piece {
            Piece::Text(text) => Entry::Assistant {
                text: text.to_owned(),
                streaming: writing && index == last,
                time: Some(time.to_owned()),
                interrupted: false,
            },
            Piece::Block(handover) => {
                let (head, more) = handover.chat_line();
                Entry::Handover {
                    head,
                    more,
                    waits: handover.blocked.is_some(),
                    full: handover.chat_body(),
                }
            }
            Piece::Writing => Entry::Handover {
                head: "Writing the round note…".to_owned(),
                more: 0,
                waits: false,
                full: String::new(),
            },
        })
        .collect()
}

/// The rows one reply block draws as: its text as `text_rows`,
/// a thinking block as its thinking row, and a tool call as none, since its card is its own row.
fn reply_block_rows(block: &AssistantContent, time: &str) -> Vec<Entry> {
    match block {
        AssistantContent::Text(text) => text_rows(&text.text, false, time),
        AssistantContent::Thinking(thinking) => vec![Entry::Thinking {
            text: thinking.thinking.clone(),
            streaming: false,
            seconds: None,
            tokens: None,
            cut: false,
        }],
        AssistantContent::ToolCall(_) => Vec::new(),
    }
}

/// The custom type of the context-size line the agent loop adds; its text names itself.
const CONTEXT_FIGURE_TYPE: &str = "context_figure";

/// Whether a reloaded user message is one Frank's harness wrote. A reload has only the stored text:
/// the stored message carries no source, so a loop run or plan prompt reloads as his. Live rows are
/// marked by the caller that pushed them, not by this text.
fn reloaded_harness(text: &str) -> bool {
    let text = text.trim_start();
    // Frank's own markup only: a typed `<div>` is his words, so a bare '<' does not mark a row.
    text.starts_with("<advisory>")
        || text.starts_with("<session-history>")
        || text.starts_with("Background job")
        || text.starts_with("Your session was interrupted")
        || text.starts_with("The conversation history")
        || text.contains("<system-notice>")
}

/// The note a harness message written for the model draws as: a title that names the message, and
/// the message's text as its body. An ask round is titled `Round`, with its round line first. `None`
/// for any other custom message.
fn harness_entry(custom: &CustomMessage) -> Option<Entry> {
    let text = user_text(&custom.content);
    let notice = frank_tools_lanes::tools::task::card::notice_body(&text);
    let (title, body) = match custom.custom_type.as_str() {
        frank_types::ASK_ROUND_TYPE => {
            let line = frank_tools_lanes::tools::task::card::round_line(custom)?;
            ("Round", format!("{line}\n{notice}"))
        }
        "playbook-reminder" => ("Playbook reminder", notice.to_owned()),
        "finish-check" => ("Finish check", notice.to_owned()),
        "verify-check" => ("Verify check", notice.to_owned()),
        "lsp-errors" => ("Language server errors", notice.to_owned()),
        "compact" => ("Compaction skipped", notice.to_owned()),
        "pause-limit" => ("Stopped at the pause limit", notice.to_owned()),
        frank_tools_lanes::tools::task::RESULT_CHECK_TYPE => {
            ("Sent back by the second look", notice.to_owned())
        }
        TODO_REMINDER_TYPE => ("Todo reminder", notice.to_owned()),
        _ => return None,
    };
    Some(Entry::Note(note_card(title, &body)))
}

/// The custom type of a stop-time todo reminder, as `frank-runtime` writes it.
const TODO_REMINDER_TYPE: &str = "todo-reminder";

/// The warning card a todo reminder draws from its `details.phases`, the open items of the list. `None` when the custom message is not a reminder or its details hold no phases.
fn todo_reminder_card(custom: &CustomMessage) -> Option<ToolCard> {
    if custom.custom_type != TODO_REMINDER_TYPE {
        return None;
    }
    let details = custom.details.as_ref();
    let CardBody::Todo(rows) = painter_body(frank_tools::todo::card_body(details)?) else {
        return None;
    };
    let open = rows
        .iter()
        .filter(|row| matches!(row, TodoRow::Task { .. }))
        .count();
    Some(ToolCard {
        id: format!("{TODO_REMINDER_TYPE}:{}", custom.timestamp),
        name: frank_tools::todo::NAME.as_str().to_owned(),
        args: format!("{open} open"),
        note: String::new(),
        status: ToolStatus::Ok,
        started: None,
        body: CardBody::TodoReminder(rows),
    })
}

/// The note a display custom message draws: titled by its type, with the ask, context-size, verdict
/// and settings messages named for what they say. Its body is the notice's text.
fn custom_notice_card(custom: &CustomMessage) -> ToolCard {
    let text = user_text(&custom.content);
    let body =
        frank_tools_lanes::tools::task::card::notice_body(custom.advisor_body().unwrap_or(&text));
    let title = match custom.custom_type.as_str() {
        "ask" => "Ask".to_owned(),
        CONTEXT_FIGURE_TYPE => "Context size".to_owned(),
        frank_tools_lanes::tools::task::RESULT_CHECK_VERDICT_TYPE => "Second look".to_owned(),
        "settings" => "Settings changed".to_owned(),
        other => capitalised(&other.replace('-', " ")),
    };
    note_card(&title, body)
}

/// `text` with its first letter capitalised.
fn capitalised(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// A notice without the `[tag] ` it starts with: a card's title already says what it is.
fn untagged(row: &str) -> &str {
    row.strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
        .map_or(row, |(_, rest)| rest)
}

/// The entry a compaction's notice draws as, titled `Compaction`. The row's time moves after its
/// words, so the closed card starts with what happened.
pub(super) fn compaction_note(row: &str) -> Entry {
    let row = untagged(row);
    let words = row
        .split_once(": ")
        .map_or_else(|| row.to_owned(), |(when, rest)| format!("{rest} ({when})"));
    Entry::Note(note_card("Compaction", &words))
}

/// The entry the fixed-context note draws as, titled `Fixed context`.
pub(super) fn fixed_context_note(note: &str) -> Entry {
    Entry::Note(note_card("Fixed context", note))
}

/// The entry a refused reply draws as, titled `Model refusal`.
pub(super) fn refusal_note(text: &str) -> Entry {
    Entry::Note(note_card("Model refusal", text))
}

/// The entry a reply cut at the length limit draws as, titled `Length limit`.
pub(super) fn length_note(text: &str) -> Entry {
    Entry::Note(note_card("Length limit", text))
}

/// One job of a `background-job` notice's `details.jobs`, as `tools::jobs::notice_details` writes it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DrawnJob {
    id: String,
    command: String,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    wall_secs: f64,
    #[serde(default)]
    truncated: bool,
    output: String,
}

fn shown_output(job: &DrawnJob) -> String {
    if !job.truncated {
        return job.output.clone();
    }
    let mut text = job.output.clone();
    if !text.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(&format!(
        "[Output truncated: earlier output was cut to the tail. The jobs tool with jobId {} shows the capture.]",
        job.id
    ));
    text
}

impl DrawnJob {
    fn status(&self) -> ToolStatus {
        if self.cancelled || self.timed_out {
            ToolStatus::Cancelled
        } else if self.exit_code == Some(0) {
            ToolStatus::Ok
        } else {
            ToolStatus::Failed
        }
    }
}

/// The words that open a job's verdict line. That line draws first in the job's output.
const VERDICT_WORDS: [&str; 9] = [
    "GREEN", "RED", "STALE", "MOVED", "LANDED", "REGATE", "DIRTY", "UNRUN", "TIMEOUT",
];

/// `output` with its first verdict line moved to the top, and that line as the needle to match. No
/// verdict line leaves `output` as it is.
fn verdict_first(output: &str) -> (Option<String>, String) {
    let mut lines: Vec<&str> = output.lines().collect();
    let Some(index) = lines.iter().position(|line| {
        VERDICT_WORDS
            .iter()
            .any(|word| *line == *word || line.starts_with(&format!("{word} ")))
    }) else {
        return (None, output.to_owned());
    };
    let verdict = lines.remove(index);
    lines.insert(0, verdict);
    (Some(verdict.to_owned()), lines.join("\n"))
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// The tool card a `background-job` notice draws from its `details.jobs`: one card for one job, one
/// card for several. `None` when the details hold no jobs, so an older session's notice draws as a
/// notice row.
fn job_card(custom: &CustomMessage) -> Option<ToolCard> {
    let jobs: Vec<DrawnJob> = custom
        .details
        .as_ref()?
        .get("jobs")
        .and_then(|jobs| serde_json::from_value(jobs.clone()).ok())?;
    if jobs.is_empty() {
        return None;
    }
    if let [job] = jobs.as_slice() {
        let (needle, text) = verdict_first(&shown_output(job));
        let body = match needle {
            Some(needle) => CardBody::Matches { text, needle },
            None => CardBody::Text(text),
        };
        return Some(ToolCard {
            id: job.id.clone(),
            name: "background-job".to_owned(),
            args: format!("{} {}", job.id, first_line(&job.command)),
            note: format!("{:.1}s", job.wall_secs),
            status: job.status(),
            started: None,
            body,
        });
    }
    let mut needles = Vec::new();
    let blocks: Vec<String> = jobs
        .iter()
        .map(|job| {
            let (needle, text) = verdict_first(&shown_output(job));
            needles.extend(needle);
            format!(
                "{} {} {:.1}s {}\n{text}",
                job.id,
                status_word(job.status()),
                job.wall_secs,
                first_line(&job.command)
            )
        })
        .collect();
    let statuses: Vec<ToolStatus> = jobs.iter().map(DrawnJob::status).collect();
    let status = if statuses.contains(&ToolStatus::Failed) {
        ToolStatus::Failed
    } else if statuses.contains(&ToolStatus::Cancelled) {
        ToolStatus::Cancelled
    } else {
        ToolStatus::Ok
    };
    let ok = statuses.iter().filter(|s| **s == ToolStatus::Ok).count();
    let failed = statuses
        .iter()
        .filter(|s| **s == ToolStatus::Failed)
        .count();
    let killed = statuses
        .iter()
        .filter(|s| **s == ToolStatus::Cancelled)
        .count();
    let mut header = format!("{} jobs finished: {ok} ok, {failed} failed", jobs.len());
    if killed > 0 {
        header.push_str(&format!(", {killed} killed"));
    }
    let text = blocks.join("\n\n");
    let body = if needles.len() == 1 {
        CardBody::Matches {
            text,
            needle: needles.remove(0),
        }
    } else {
        CardBody::Text(text)
    };
    Some(ToolCard {
        id: jobs
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>()
            .join("+"),
        name: "background-job".to_owned(),
        args: header,
        note: String::new(),
        status,
        started: None,
        body,
    })
}

fn status_word(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Ok => "ok",
        ToolStatus::Failed => "failed",
        ToolStatus::Cancelled => "cancelled",
        ToolStatus::Pending => "pending",
    }
}

/// The `(kind, text)` runs of consecutive parts of one kind, with the whitespace removed from
/// their text and parts that are only whitespace skipped. Deltas carry whitespace the blocks trim
/// away, so a streamed reply compares equal to its content; words and their order still decide.
fn kind_runs<'a>(parts: impl Iterator<Item = (RunKind, &'a str)>) -> Vec<(RunKind, String)> {
    let mut runs: Vec<(RunKind, String)> = Vec::new();
    for (kind, text) in parts {
        let kept: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        if kept.is_empty() {
            continue;
        }
        match runs.last_mut() {
            Some((last, run)) if *last == kind => run.push_str(&kept),
            _ => runs.push((kind, kept)),
        }
    }
    runs
}

/// Whether a block draws no row: a text or thinking block that is only whitespace.
pub(super) fn is_blank(block: &AssistantContent) -> bool {
    match block {
        AssistantContent::Text(text) => text.text.trim().is_empty(),
        AssistantContent::Thinking(thinking) => thinking.thinking.trim().is_empty(),
        AssistantContent::ToolCall(_) => false,
    }
}

/// The skill name and the text after the block, for a user message that is an expanded `<skill>`
/// block (the template in `assets/texts/skill_invocation.md`). `None` for any other text.
pub(super) fn skill_block(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("<skill name=\"")?;
    let (name, rest) = rest.split_once('"')?;
    let rest = rest.strip_prefix(" location=\"")?;
    let (_, rest) = rest.split_once('"')?;
    let (_, after) = rest.split_once("</skill>")?;
    Some((name, after.trim()))
}

/// Whether a replay folds the session archive's decisions, and from which earlier bound.
#[derive(Clone, Copy)]
pub(super) enum DecisionFloor {
    /// An older page adds none: the full transcript replay already drew them.
    Skip,
    /// A whole-transcript replay uses this original branch lower bound, falling back to the
    /// messages' own first timestamp when it is unknown.
    Full(Option<i64>),
}

impl ChatState {
    /// A session's messages as rows, without touching the chat's own transcript, its stream or its
    /// footer: the read-only child view draws through this.
    /// `newer` is the search set: the loaded messages after `messages`. A call that `messages` left
    /// pending takes its result from there, so an older page's card settles when its result sits in
    /// the rows already drawn.
    pub(super) fn replay_rows(
        &self,
        messages: &[Message],
        newer: &[Message],
        decisions: DecisionFloor,
        round: bool,
    ) -> Rows {
        let mut rows = Rows::default();
        let mut sums = TurnSums::default();
        let mut turn = TurnOwner::default();
        // `round` is the round state before `messages`' first message; the messages move it on.
        let mut run = RoundRun::starting(round);
        for message in messages {
            run.see(message);
            match message {
                Message::System(_) => {}
                Message::User(user) => {
                    sums.begin(user.timestamp, self.minute_at(user.timestamp));
                    self.replay_user(user, &mut rows, &mut turn);
                }
                Message::Custom(custom) => {
                    if custom.display {
                        // Every row a harness message draws is in its turn, as `place` draws it live.
                        if custom.custom_type == frank_types::ASK_ROUND_TYPE {
                            sums.begin(custom.timestamp, self.minute_at(custom.timestamp));
                            turn.round();
                        } else {
                            turn.harness();
                        }
                        if let Some(card) = job_card(custom) {
                            rows.push_fold(Entry::Tool(card), turn.next_fold());
                            continue;
                        }
                        if rules_card::fold_advisor(&mut rows, custom) {
                            continue;
                        }
                        if let Some(entry) = advisor_entry(custom) {
                            rows.push_fold(entry, turn.next_fold());
                            continue;
                        }
                        if let Some(entry) = custom_rule_entry(custom) {
                            rows.push_fold(entry, turn.next_fold());
                            rules_card::fold(&mut rows, custom);
                            continue;
                        }
                        if let Some(card) = todo_reminder_card(custom) {
                            rows.push_fold(Entry::Tool(card), turn.next_fold());
                            continue;
                        }
                        if let Some(entry) = harness_entry(custom) {
                            rows.push_fold(entry, turn.next_fold());
                            continue;
                        }
                        let text = user_text(&custom.content);
                        let time = self.time_at(custom.timestamp);
                        match result_entries(&text, &time, &self.texts) {
                            Some(drawn) => {
                                for entry in drawn {
                                    rows.push_fold(entry, turn.next_fold());
                                }
                            }
                            None => rows.push_fold(
                                Entry::Note(custom_notice_card(custom)),
                                turn.next_fold(),
                            ),
                        }
                    }
                }
                Message::Assistant(reply) => {
                    let from = rows.len();
                    self.replay_reply(reply, &mut rows, &mut turn);
                    let time = self.minute_at(reply.timestamp);
                    record_reply(&mut rows, &mut sums, reply, from, &time);
                    if reply.stop_reason.ends_turn() {
                        turn.end();
                    }
                }
                Message::ToolResult(result) => {
                    let outcome = tool_outcome(&result.tool_name, result, &self.texts, &self.model);
                    settle_card(&mut rows, &result.tool_call_id, outcome);
                }
            }
        }
        for message in newer {
            match message {
                Message::ToolResult(result) => {
                    let outcome = tool_outcome(&result.tool_name, result, &self.texts, &self.model);
                    settle_card(&mut rows, &result.tool_call_id, outcome);
                }
                Message::User(user) => {
                    settle_open_ask(&mut rows, &user_text(&user.content));
                }
                _ => {}
            }
        }
        // The decisions the archive recorded inside the active branch's span, after the rules it folded itself.
        if let DecisionFloor::Full(branch_from_ms) = decisions {
            self.fold_session_decisions(&mut rows, messages, branch_from_ms);
        }
        rules_card::number_stops(&mut rows);
        rows.open_turn = turn;
        rows.open_round = run;
        rows
    }

    /// Pushes the error row that ends a failed turn, and marks the turn failed.
    pub fn fail_turn(&mut self, text: String) {
        self.last_end = Some(ReplyEnd::Failed);
        self.flush_stream();
        // A failed reply already drew its own error row, and the turn's end repeats that message as
        // `...: <message>`. Show the failure once.
        let shown = self
            .entries
            .iter()
            .rev()
            .find(|entry| !matches!(entry, Entry::User { .. } | Entry::AgentNotes(_)));
        if let Some(Entry::Error { text: last, .. }) = shown
            && text.ends_with(&format!(": {last}"))
        {
            return;
        }
        self.push_error_row(text);
    }

    /// Pushes a user row for `text` without touching the input: the row a message that was not typed
    /// here, such as `/plan-review`'s execute prompt, shows above its reply. The row is his.
    pub fn push_user(&mut self, text: &str) {
        self.push_user_row(text, false);
    }

    /// `push_user` for a round Frank sends itself (a loop run, a plan's execute prompt, a command's own
    /// prompt). It draws the same row, marked harness so `buried_answer` never takes it for his words.
    pub fn push_harness_user(&mut self, text: &str) {
        self.push_user_row(text, true);
    }

    fn push_user_row(&mut self, text: &str, harness: bool) {
        self.flush_stream();
        self.turn_owner.user();
        self.push_row(Entry::User {
            text: text.to_owned(),
            time: clock_hms(self.zone),
            images: Vec::new(),
            harness,
        });
    }

    /// Shows the user rows a background-job wake sends to the model. A delivered child batch draws
    /// its notice line and its cards. A display Custom notice is drawn by its turn's MessageStart,
    /// with the masked text (an earlier issue), so this draws nothing for it. Blank text is skipped.
    pub fn push_wake_messages(&mut self, messages: &[Message]) {
        self.flush_stream();
        for message in messages {
            let Message::User(user) = message else {
                continue;
            };
            let text = user_text(&user.content);
            if text.trim().is_empty() {
                continue;
            }
            // A wake is the harness's message, not the user's: it opens a turn, or joins the open one.
            self.turn_owner.harness();
            if self.push_result_cards(&text) {
                continue;
            }
            self.push_row(Entry::User {
                text,
                time: clock_hms(self.zone),
                images: Vec::new(),
                harness: true,
            });
        }
    }

    /// Draws a delivered child batch as its notice line and one card per job, and says whether
    /// `text` was one. A batch whose cards are all drawn is not drawn again, because a wake shows
    /// its messages and the turn that runs them delivers the same messages.
    pub(super) fn push_result_cards(&mut self, text: &str) -> bool {
        let Some(rows) = result_entries(text, &clock_hms(self.zone), &self.texts) else {
            return false;
        };
        self.flush_stream();
        let fresh = rows.iter().any(|row| match row {
            Entry::Message(message) => !self.has_card(&message.id),
            Entry::Pointers(pointers) => pointers
                .iter()
                .any(|pointer| pointer.id.as_deref().is_some_and(|id| !self.has_card(id))),
            _ => false,
        });
        if fresh {
            self.extend_rows(rows);
        }
        true
    }

    /// Whether a card with `id` is already on the transcript, as a message card or as the pointer
    /// line that points at it.
    pub(super) fn has_card(&self, id: &str) -> bool {
        self.entries.iter().any(|entry| match entry {
            Entry::Message(drawn) => drawn.id == id,
            Entry::Pointers(pointers) => pointers.iter().any(|p| p.id.as_deref() == Some(id)),
            _ => false,
        })
    }

    /// Adds a notice row. A notice before a streaming reply goes in ahead of it, so the reply keeps
    /// its one row, unless the row ahead of the reply already has the same text. Every other notice
    /// stacks below the row before it, so command output stays on screen. Hub mail and child results
    /// are message cards, not notices. A line that
    /// should replace its own earlier copy goes through `push_status`.
    pub fn push_notice(&mut self, text: String) {
        self.push_notice_as(Entry::Notice(text), false);
    }

    /// `push_notice` for an entry, a notice or a note card. It is a harness message when `harness` is
    /// set, and opens or joins the harness turn. Any other entry is plain, so command output never folds.
    pub(super) fn push_notice_as(&mut self, entry: Entry, harness: bool) {
        self.flush_stream();
        if harness {
            self.turn_owner.harness();
        }
        let fold = |turn: &mut TurnOwner| {
            if harness {
                turn.next_fold()
            } else {
                TurnFold::Plain
            }
        };
        if matches!(
            self.entries.last(),
            Some(Entry::Assistant {
                streaming: true,
                ..
            })
        ) {
            let at = self.entries.len() - 1;
            let repeated = at > 0 && self.entries[at - 1] == entry;
            if !repeated {
                let fold = fold(&mut self.turn_owner);
                self.entries.insert_fold(at, entry, fold);
            }
        } else {
            let fold = fold(&mut self.turn_owner);
            self.push_row_as(entry, fold);
        }
    }

    /// Adds a status line: a toggle or cycle key's confirmation. It replaces the row before it
    /// only when that row is the status line this method drew last, so repeated presses of one key
    /// keep one row and never overwrite command output or mail.
    pub fn push_status(&mut self, text: String) {
        self.flush_stream();
        let replaces = matches!(
            (self.entries.last(), &self.status_text),
            (Some(Entry::Notice(last)), Some(status)) if last == status
        );
        if replaces {
            if let Some(Entry::Notice(last)) = self.last_row_mut() {
                last.clone_from(&text);
            }
        } else {
            self.push_notice(text.clone());
        }
        self.status_text = Some(text);
    }

    /// Draws the notice a rejoin left, then settles the cards the mirror it fetched answers.
    pub fn draw_rejoin(&mut self, rejoin: &Rejoin, messages: &[Message]) {
        let (title, notice) = match &rejoin.note {
            Some(note) => ("Daemon", note.clone()),
            None if rejoin.restarted => (
                "Daemon restarted",
                self.texts.daemon_restarted_notice.clone(),
            ),
            None => ("Daemon rejoined", self.texts.daemon_rejoined_notice.clone()),
        };
        self.push_row_entry(Entry::Note(note_card(title, &notice)));
        if rejoin.stopped {
            let stopped = self.texts.daemon_stopped_notice.clone();
            self.push_row_entry(Entry::Note(note_card("Daemon stopped", &stopped)));
        }
        self.reconcile_rejoin(messages, rejoin.running);
    }

    /// Settles the calls still in flight against the mirror a rejoin fetched, by what the daemon holds:
    ///
    /// | turn at the rejoin | mirror holds the call's `ToolResult` | mirror holds the call committed, no result | mirror does not know the call |
    /// |---|---|---|---|
    /// | running | its card takes the result | card stays pending: the execution still runs | card stays pending: the arguments still stream |
    /// | ended | its card takes the result | cancelled | cancelled |
    ///
    /// A `task` call whose child still runs has a spawn receipt as its result, and the receipt keeps its card
    /// pending. A call that took its result, or was cancelled, leaves the in-flight list. A running turn's other
    /// calls stay there for the events its rejoined connection brings.
    pub fn reconcile_rejoin(&mut self, messages: &[Message], running: bool) {
        // The cut may have lost part of the open reply's text.
        self.run_raw.clear();
        self.reply_whole = false;
        for call in std::mem::take(&mut self.streamed) {
            // A start that named no id drew its card under `card_key`, not under its empty id.
            let key = call.card_key();
            let result = messages.iter().find_map(|message| match message {
                Message::ToolResult(result) if result.tool_call_id == key => Some(result),
                _ => None,
            });
            match (result, running) {
                (Some(result), _) => {
                    let outcome = tool_outcome(&result.tool_name, result, &self.texts, &self.model);
                    if let Some(index) = settle_card(&mut self.entries, &key, outcome) {
                        self.touch_row(index);
                    }
                }
                (None, true) => self.streamed.push(call),
                (None, false) => self.cancel_card(&key),
            }
        }
    }

    /// Adds a warning row after the row before it, even a streaming reply.
    pub fn push_warning(&mut self, text: String) {
        self.push_row_notice(text);
    }

    /// Adds a notice row after the row before it, even a streaming reply, where `push_notice` goes
    /// in ahead of the reply.
    pub fn push_row_notice(&mut self, text: String) {
        self.flush_stream();
        self.push_row_as(Entry::Notice(text), TurnFold::Plain);
    }

    /// Adds an entry after the row before it, even a streaming reply, as `push_row_notice` adds a
    /// notice.
    pub fn push_row_entry(&mut self, entry: Entry) {
        self.flush_stream();
        self.push_row_as(entry, TurnFold::Plain);
    }

    /// Starts the effect for `surface` on the transcript's newest row, where a message, an error or
    /// a compaction just landed.
    pub fn fx_on_newest(&mut self, surface: FxSurface) {
        let newest = self.drawn_entries().len().checked_sub(1);
        self.sidebar.fx_trigger(surface, newest);
    }

    /// Stops the tool-running slot. Every pending tool card plays its own loop, which the chat app
    /// draws over the card and drops when the card is no longer pending, so the slot never follows
    /// one card.
    pub(super) fn sync_running_fx(&mut self) {
        self.sidebar.fx_stop(FxSurface::ToolRunning);
    }

    /// Folds a child's settle update that arrived while no turn ran into the roster, and says
    /// whether the panel has news: a child settled, or the card moved. Nothing else of an idle
    /// event is drawn.
    pub fn note_idle_event(&mut self, event: &AgentEvent) -> bool {
        let AgentEvent::ToolExecutionUpdate {
            tool_call_id,
            tool_name,
            content,
            details,
            ..
        } = event
        else {
            return false;
        };
        let settled = self.record_live_roster(tool_name, false, details.as_ref());
        if tool_name != frank_tools_lanes::tools::task::NAME.as_str() {
            return false;
        }
        // A `task` card outlives the call that started it, so a child that settles while no turn
        // runs still moves the card's rows and settles the card. A card that moved is news too.
        let moved = self.refresh_live_card(tool_call_id, details.as_ref(), content);
        settled || moved
    }

    /// Folds one agent event in: its counters now, its rows now or behind the paced reveal.
    pub fn apply(&mut self, event: AgentEvent) {
        self.last_event = Some(frank_types::now_ms());
        self.observe(&event);
        let news = self.tool_news(&event);
        match self.stream.as_ref() {
            None => self.place(event),
            Some(_) if news => self.place(event),
            Some(_) if !self.held.is_empty() => self.held.push_back(event),
            Some(_) => self.enqueue(event),
        }
    }

    /// Hands `event` to the paced reveal: text joins the buffer, the rest applies or waits.
    pub(super) fn enqueue(&mut self, event: AgentEvent) {
        let Some(buffer) = self.stream.as_mut() else {
            self.place(event);
            return;
        };
        let ops = match &event {
            AgentEvent::MessageUpdate {
                event: AssistantMessageEvent::TextDelta { delta, .. },
            } => buffer.push_text(delta),
            AgentEvent::MessageUpdate {
                event: AssistantMessageEvent::ThinkingDelta { delta, .. },
            } => buffer.push_reasoning(delta),
            // A stream event that adds no text changes no row, so it places at once. Tool-call events
            // place from `apply` through `tool_news`, so they never wait here.
            AgentEvent::MessageUpdate { .. } => {
                self.place(event);
                return;
            }
            _ if buffer.is_empty() => {
                self.place(event);
                return;
            }
            _ => {
                self.held.push_back(event);
                return;
            }
        };
        self.clear_retry_status();
        self.apply_ops(ops);
    }

    /// Puts revealed text at the end of the transcript.
    pub(super) fn apply_ops(&mut self, ops: Vec<StreamOp>) {
        for op in ops {
            match op {
                StreamOp::Text(text) => self.append_text(&text),
                StreamOp::Reasoning(text) => self.append_thinking(&text),
            }
        }
    }

    /// The part of an event that counts at arrival: the decode rate, the last reply's stats and
    /// the rosters, which the side panel and the footer read whether or not the text is shown yet.
    pub(super) fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::Call { call } => {
                // Every call the runtime records in the session is counted here too, so the live
                // session total equals the one summed from the session's call rows.
                self.turn_sums.add_call(call);
                if frank_runtime::runtime::completed_reply(call) {
                    self.last_reply = Some(call.clone());
                    self.timing_stale = false;
                    self.footer_inputs += 1;
                }
            }
            AgentEvent::MessageEnd {
                message: Message::Assistant(_),
            } => {
                self.reply_open = false;
                self.text_streaming = false;
                self.first_content = None;
            }
            AgentEvent::MessageUpdate {
                event:
                    AssistantMessageEvent::TextDelta { delta, .. }
                    | AssistantMessageEvent::ThinkingDelta { delta, .. }
                    | AssistantMessageEvent::ToolcallDelta { delta, .. },
            } => {
                self.text_streaming |= matches!(
                    event,
                    AgentEvent::MessageUpdate {
                        event: AssistantMessageEvent::TextDelta { .. }
                    }
                );
                self.note_content(delta.chars().count());
            }
            AgentEvent::ToolExecutionUpdate {
                tool_name, details, ..
            } => {
                self.record_live_roster(tool_name, false, details.as_ref());
            }
            AgentEvent::ToolExecutionEnd {
                tool_name, result, ..
            } => {
                self.tools_running = self.tools_running.saturating_sub(1);
                self.record_live_roster(tool_name, result.is_error, result.details.as_ref());
            }
            AgentEvent::MessageStart {
                message: Message::Assistant(_),
            } => {
                self.reply_open = true;
                self.text_streaming = false;
                self.first_content = None;
                self.streamed_chars = 0;
            }
            AgentEvent::ToolExecutionStart { .. } => self.tools_running += 1,
            _ => {}
        }
    }

    /// The part of an event that changes the transcript's rows.
    pub(super) fn place(&mut self, event: AgentEvent) {
        self.marks.apply(&event);
        // The round state moves with the messages as the transcript places them.
        if let AgentEvent::MessageStart { message } | AgentEvent::MessageEnd { message } = &event {
            self.round.see(message);
            if matches!(message, Message::Assistant(_)) {
                self.reply_whole = matches!(event, AgentEvent::MessageStart { .. });
            }
        }
        match event {
            AgentEvent::MessageEnd {
                message: Message::Assistant(reply),
            } => {
                // A reply this state already finished ends again: its rows stand above
                // `reply_from`, so `show_unstreamed` would draw the whole block a second time.
                // The identity is the timestamp and the fingerprint together: a distinct reply
                // in the same millisecond (different content or `response_id`) draws normally.
                // A new user prompt clears it, so a reply of a later turn with the same timestamp
                // and content is never taken for a re-emission of the one before it.
                let identity = (reply.timestamp, ReplyFingerprint::of(&reply));
                if self.last_finished_reply.as_ref() == Some(&identity) {
                    return;
                }
                self.show_unstreamed(&reply);
                self.finish_reply(&reply);
                self.last_finished_reply = Some(identity);
                self.last_end = Some(ReplyEnd::of(reply.stop_reason));
                if reply.stop_reason == StopReason::Aborted {
                    self.mark_interrupted();
                }
                if reply.stop_reason == StopReason::Refusal {
                    self.push_notice_as(refusal_note(&refusal_text(&reply)), false);
                }
                if let Some(text) = failure_text(&reply) {
                    match reply.stop_reason {
                        StopReason::Length => self.push_notice_as(length_note(&text), false),
                        StopReason::Aborted => {}
                        _ => self.push_error_row(text),
                    }
                }
                // After every row this reply pushed, so the turn footer keys to the turn's last row.
                let time = self.minute_at(reply.timestamp);
                record_reply(
                    &mut self.entries,
                    &mut self.turn_sums,
                    &reply,
                    self.reply_from,
                    &time,
                );
                // The next reply starts its slice here, after every row this arm pushed
                // (the interrupted marker included): a reply that finishes without a
                // MessageStart must not inherit this reply's rows as its streamed evidence.
                self.reply_from = self.entries.len();
            }
            AgentEvent::MessageEnd {
                message: Message::ToolResult(result),
            } => {
                // A call whose end event came first has taken its result already, so it is not applied twice.
                if self
                    .streamed
                    .iter()
                    .any(|call| call.id == result.tool_call_id)
                {
                    let outcome = tool_outcome(&result.tool_name, &result, &self.texts, &self.model);
                    self.finish_call(&result.tool_call_id, outcome);
                }
            }
            AgentEvent::MessageUpdate { event } => {
                self.clear_retry_status();
                match event {
                    AssistantMessageEvent::TextDelta { delta, .. } => self.append_text(&delta),
                    AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                        self.append_thinking(&delta)
                    }
                    // A start with no id still streams: its card is keyed by its content index until the call's
                    // execution re-keys it to the call's id. A start whose id the transcript already holds draws
                    // no streamed card.
                    AssistantMessageEvent::ToolcallStart {
                        content_index,
                        name,
                        id,
                    } => {
                        if id.as_deref().is_none_or(|id| !self.call_id_known(id)) {
                            let call = StreamedCall {
                                content_index: Some(content_index),
                                id: id.unwrap_or_default(),
                                name,
                                args: String::new(),
                                claimed: false,
                                cut: false,
                            };
                            if !call.name.is_empty() {
                                self.open_streamed_card(&call);
                            }
                            self.streamed.push(call);
                        }
                    }
                    AssistantMessageEvent::ToolcallDelta {
                        content_index,
                        delta,
                    } => self.stream_call(content_index, &delta),
                    _ => {}
                }
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
                ..
            } => {
                // A tool call after a compaction start means the summary is over, however it
                // ended: the row must not keep saying `compacting` through the tool's run.
                self.set_compacting(false);
                self.start_call(&tool_call_id, &tool_name, &args);
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                content,
                details,
                ..
            } => {
                if tool_name == frank_tools_lanes::tools::task::NAME.as_str() {
                    self.refresh_live_card(&tool_call_id, details.as_ref(), &content);
                } else {
                    let wrote = if let Some(Entry::Tool(card)) = self
                        .entries
                        .iter_mut()
                        .rev()
                        .find(|e| matches!(e, Entry::Tool(card) if card.id == tool_call_id))
                        && card.status == ToolStatus::Pending
                    {
                        card.body = CardBody::Text(output_text(&content));
                        true
                    } else {
                        false
                    };
                    if wrote {
                        self.touch_tool(&tool_call_id);
                    }
                }
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                result,
                ..
            } => {
                let outcome = tool_outcome(&tool_name, &result, &self.texts, &self.model);
                self.finish_call(&tool_call_id, outcome);
                if tool_name == frank_tools_lanes::tools::task::NAME.as_str() {
                    self.sync_task_tails(&tool_call_id, result.details.as_ref());
                }
            }
            AgentEvent::MessageStart {
                message: Message::User(user),
            } => {
                let text = user_text(&user.content);
                self.user_turn(&text);
                self.last_end = None;
                if let Some(row) = settle_open_ask(&mut self.entries, &text) {
                    self.touch_row(row);
                }
                self.deliver_queued(&text);
                self.align_user_time(&text, user.timestamp);
                // A new prompt opens a new turn: the reply that finishes this turn is never the
                // duplicate of the reply that finished the turn before it.
                self.last_finished_reply = None;
                self.turn_sums
                    .begin(user.timestamp, self.minute_at(user.timestamp));
                // A queued paste has no cards until this message arrives; a submit already
                // attached the same cards, so writing them again is the same row. The kitty id
                // of a card with the same PNG stays, so the terminal keeps one copy of the image.
                let mut cards = self.pasted_cards(&user_images(&user.content));
                if let Some(Entry::User {
                    images,
                    text: shown,
                    ..
                }) = self.last_row_mut()
                    && shown == &text
                {
                    for (card, old) in cards.iter_mut().zip(images.iter()) {
                        if card.png_base64 == old.png_base64 {
                            card.kitty_id = old.kitty_id;
                        }
                    }
                    *images = cards;
                }
            }
            AgentEvent::MessageStart {
                message: Message::Custom(custom),
            } => {
                self.last_end = None;
                if custom.display {
                    if custom.custom_type == frank_types::ASK_ROUND_TYPE {
                        self.turn_sums
                            .begin(custom.timestamp, self.minute_at(custom.timestamp));
                        self.turn_owner.round();
                    } else {
                        self.turn_owner.harness();
                    }
                    match job_card(&custom) {
                        Some(card) => {
                            let surface = if card.status == ToolStatus::Ok {
                                FxSurface::ToolDone
                            } else {
                                FxSurface::ToolFailed
                            };
                            self.flush_stream();
                            self.push_row(Entry::Tool(card));
                            self.fx_on_newest(surface);
                        }
                        None => {
                            if rules_card::fold_advisor(&mut self.entries, &custom) {
                                self.touch_tool(rules_card::RULES_CARD_ID);
                            } else if let Some(entry) = advisor_entry(&custom) {
                                self.push_row(entry);
                            } else if let Some(entry) = custom_rule_entry(&custom) {
                                self.push_row(entry);
                                self.fold_live(&custom);
                                rules_card::number_stops(&mut self.entries);
                            } else if let Some(card) = todo_reminder_card(&custom) {
                                self.flush_stream();
                                self.push_row(Entry::Tool(card));
                            } else if let Some(entry) = harness_entry(&custom) {
                                self.flush_stream();
                                self.push_row(entry);
                            } else {
                                let text = user_text(&custom.content);
                                if !self.push_result_cards(&text) {
                                    self.push_notice_as(
                                        Entry::Note(custom_notice_card(&custom)),
                                        true,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            AgentEvent::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                error_message,
            } => {
                let notice = frank_types::FailureCode::RELAY_UNREACHABLE;
                if !self.relay_outage_noted && error_message.contains(notice) {
                    self.push_notice(notice.to_owned());
                    self.relay_outage_noted = true;
                }
                self.set_retry_status(attempt, max_attempts, delay_ms);
            }
            AgentEvent::AgentStart => self.relay_outage_noted = false,
            AgentEvent::AgentEnd { .. } => {
                self.relay_outage_noted = false;
                self.turn_owner.end();
                self.entries.close_turn();
            }
            AgentEvent::RetryFinished { .. } => {
                self.relay_outage_noted = false;
                self.clear_retry_status();
            }
            AgentEvent::CompactionStart => self.set_compacting(true),
            AgentEvent::Compaction {
                tokens_before,
                tokens_after,
                timestamp,
            } => {
                self.set_compacting(false);
                // The daemon's history is now the compacted context, so the rows drawn above no longer
                // index it; a PageUp must not send the old start as `before` (it would draw the context twice).
                // A page fetched for the old context must not land on the new one.
                self.drop_load();
                self.drawn_start = 0;
                self.history_moved = true;
                let fact = CompactionFact::new(&timestamp, tokens_before, tokens_after);
                let row = self.compaction_row(&fact);
                self.compactions.push(fact);
                self.push_notice_as(compaction_note(&row), false);
                self.fx_on_newest(FxSurface::Compaction);
            }
            AgentEvent::FixedContextNote { note } => {
                self.fixed_note = Some(note.clone());
                self.push_notice_as(fixed_context_note(&note), false);
            }
            AgentEvent::MessageStart {
                message: Message::Assistant(reply),
            } => {
                // A reply after a compaction start means the summary is over, however it ended.
                self.set_compacting(false);
                // A reply still open here was cut off and is being retried: it never gets a
                // `MessageEnd`, so the retry must not stream into its row.
                self.settle_streaming();
                self.reply_from = self.entries.len();
                self.reply_time = Some(self.time_at(reply.timestamp));
                // A streamed call whose tool never adopted it is settled here, so its card stops.
                self.settle_streamed();
                self.clear_retry_status();
            }
            _ => {}
        }
    }

    /// Marks the reply that Escape cut short. The last entry takes the flag when it is an assistant
    /// reply; otherwise an empty reply carries it.
    pub fn mark_interrupted(&mut self) {
        self.flush_stream();
        self.settle_streaming();
        if let Some(Entry::Assistant { interrupted, .. }) = self.last_row_mut() {
            *interrupted = true;
            return;
        }
        if let Some(Entry::Thinking { cut, .. }) = self.last_row_mut() {
            *cut = true;
        }
        let time = self
            .reply_time
            .clone()
            .unwrap_or_else(|| clock_hms(self.zone));
        self.push_row(Entry::Assistant {
            text: String::new(),
            streaming: false,
            time: Some(time),
            interrupted: true,
        });
    }

    /// Whether the newest transcript row is a reply an interrupt cut short. Messages between agents
    /// land at any time, so they do not count as the newest row.
    pub fn last_turn_interrupted(&self) -> bool {
        matches!(
            self.entries
                .iter()
                .rev()
                .find(|entry| !matches!(entry, Entry::AgentNotes(_))),
            Some(Entry::Assistant {
                interrupted: true,
                ..
            })
        )
    }

    /// Adds a failed request's row. When the run's newest entry is an error with the same text, and
    /// only user messages came after it, that row's count goes up and it moves to the end.
    pub fn push_error(&mut self, text: String) {
        self.flush_stream();
        self.push_error_row(text);
    }

    /// `push_error` without showing what the paced reveal holds: a held event's own error row.
    pub(super) fn push_error_row(&mut self, text: String) {
        error_row(&mut self.entries, text);
        self.fx_on_newest(FxSurface::Error);
    }

    /// Opens or folds every block at once: open is set when not both kinds are already open.
    pub fn toggle_expanded(&mut self) {
        let open = !(self.expanded_thinking && self.expanded_bodies);
        self.expanded_thinking = open;
        self.expanded_bodies = open;
    }

    pub fn toggle_thinking_expanded(&mut self) {
        self.expanded_thinking = !self.expanded_thinking;
    }

    pub fn toggle_bodies_expanded(&mut self) {
        self.expanded_bodies = !self.expanded_bodies;
    }

    /// Draws the text and thinking blocks of a reply that streamed none of them. A provider that
    /// returns a block whole, in its closing event with no delta, leaves nothing for the deltas to
    /// draw, so the message that ends the reply is the only place the block is. pi's
    /// `message_end` handler draws the ended message's content the same way.
    pub(super) fn show_unstreamed(&mut self, reply: &AssistantMessage) {
        let from = self.reply_from.min(self.entries.len());
        // The reply's rows in content order: a tool call's card is its own row, and the text is split
        // where its hand-over block sits.
        let time = self
            .reply_time
            .clone()
            .unwrap_or_else(|| clock_hms(self.zone));
        let drawn: Vec<Entry> = reply
            .content
            .iter()
            .filter(|block| !is_blank(block))
            .flat_map(|block| reply_block_rows(block, &time))
            .collect();
        let streamed = kind_runs(self.entries[from..].iter().filter_map(run_part));
        if streamed == kind_runs(drawn.iter().filter_map(run_part)) {
            return;
        }
        // The rows streamed a hole, a cut tail or nothing: the reply's blocks are drawn again, in
        // content order, where its first row stood.
        let stale: Vec<usize> = (from..self.entries.len())
            .filter(|&at| {
                matches!(
                    self.entries[at],
                    Entry::Assistant { .. } | Entry::Thinking { .. } | Entry::Handover { .. }
                )
            })
            .collect();
        for &at in stale.iter().rev() {
            self.remove_row(at);
        }
        let at = stale.first().copied().unwrap_or(from);
        for (offset, entry) in drawn.into_iter().enumerate() {
            let fold = self.turn_owner.fold_of(&entry);
            self.entries.insert_fold(at + offset, entry, fold);
        }
    }

    /// Ends every streaming entry. The time is stamped on the reply's Assistant entry only when it
    /// has one, so a reply with no text adds no block. A reply that is not aborted or an error
    /// names the footer model from its provider and id. An aborted or error reply keeps the last model.
    /// A call the stream never named is dropped by the provider, so it will not run: its record goes
    /// here, or the footer would keep reporting a tool.
    pub(super) fn finish_reply(&mut self, reply: &AssistantMessage) {
        self.settle_streaming();
        self.streamed.retain(|call| call.claimed || !call.name.is_empty());
        if !matches!(reply.stop_reason, StopReason::Aborted | StopReason::Error) {
            self.show_model(&reply.provider, &reply.model);
        }
    }

    /// Gives the newest user row with `text` the time of the message the session recorded, so the
    /// row reads the same live and after a reload.
    pub(super) fn align_user_time(&mut self, text: &str, millis: u64) {
        let at = self.time_at(millis);
        let wrote = if let Some(Entry::User { time, .. }) = self
            .entries
            .iter_mut()
            .rev()
            .find(|entry| matches!(entry, Entry::User { text: shown, .. } if shown == text))
        {
            *time = at;
            true
        } else {
            false
        };
        if wrote
            && let Some(at_row) = self.entries.iter().rposition(
                |entry| matches!(entry, Entry::User { text: shown, .. } if shown == text),
            )
        {
            self.touch_row(at_row);
        }
    }

    /// Sets the turn a user message opens: a delivered harness batch opens a harness turn, and any
    /// other user message is the user's own.
    pub(super) fn user_turn(&mut self, text: &str) {
        if result_entries(text, "", &self.texts).is_some() {
            self.turn_owner.harness();
        } else {
            self.turn_owner.user();
        }
    }

    /// Moves a delivered queued message from the mirror into the transcript. A user message that
    /// matches nothing queued is the prompt `submit` already pushed, so it is ignored.
    pub(super) fn deliver_queued(&mut self, text: &str) {
        if self.push_result_cards(text) {
            return;
        }
        // A steer is retired by the id the daemon echoed, which resolves to the text it was queued
        // under; one the turn ended before draining was never echoed, and every follow-up is
        // matched by the text it landed as.
        let by_id = self
            .take_landed(text)
            .and_then(|client_id| self.take_steer_id(&client_id));
        let queued = by_id.as_deref().unwrap_or(text);
        // The delivered row leaves the mirror it was in, and the owned row with it. A foreign
        // row's delivery removes no owned row.
        let steer = take_first(&mut self.steering, queued);
        let delivered = steer || take_first(&mut self.follow_up, text);
        self.retain_queued();
        let foreign = !delivered && std::mem::take(&mut self.follows_foreign_turn);
        if delivered || foreign {
            // A delivered line is one he typed here; a foreign turn's prompt was not, so it is Frank's.
            self.push_row(Entry::User {
                text: text.to_owned(),
                time: clock_hms(self.zone),
                images: Vec::new(),
                harness: !delivered || script_notice_body(text).is_some(),
            });
            self.fx_on_newest(FxSurface::NewMessage);
        }
    }

    /// One user message as the replay draws it. A blank message draws no row. A handoff summary
    /// draws the handoff notice, a compaction summary the compaction notice, and a branch summary
    /// the branch notice; none of them draws a user row. An expanded skill block draws a notice, as
    /// pi's collapsed rows do; text after a skill block is the user's own message and stays a row. A
    /// delivered child batch draws its notice line and one card per job.
    pub(super) fn replay_user(&self, user: &UserMessage, rows: &mut Rows, turn: &mut TurnOwner) {
        let text = user_text(&user.content);
        let images = self.pasted_cards(&user_images(&user.content));
        if text.trim().is_empty() && images.is_empty() {
            return;
        }
        settle_open_ask(rows, &text);
        let time = self.time_at(user.timestamp);
        // The same turn rule as `user_turn` on the live path: a delivered batch is the harness's.
        let drawn = result_entries(&text, &time, &self.texts);
        if drawn.is_some() {
            turn.harness();
        } else {
            turn.user();
        }
        if text.starts_with(HANDOFF_SUMMARY_PREFIX) {
            rows.push(Entry::Note(note_card(
                "Handoff",
                untagged(&self.texts.handoff_notice),
            )));
        } else if text.starts_with(COMPACTION_SUMMARY_PREFIX) {
            let row = self
                .compactions
                .iter()
                .find(|fact| fact.at_ms == user.timestamp)
                .map_or_else(
                    || self.texts.compaction_notice.clone(),
                    |fact| self.compaction_row(fact),
                );
            rows.push(compaction_note(&row));
        } else if text.starts_with(BRANCH_SUMMARY_PREFIX) {
            rows.push(Entry::Note(note_card(
                "Branch summary",
                untagged(&self.texts.branch_summary_notice),
            )));
        } else if let Some((name, rest)) = skill_block(&text) {
            rows.push(Entry::Notice(
                self.texts.skill_notice.replace("{name}", name),
            ));
            if !rest.is_empty() || !images.is_empty() {
                rows.push(Entry::User {
                    text: rest.to_owned(),
                    time,
                    images,
                    harness: false,
                });
            }
        } else if let Some(drawn) = drawn {
            for entry in drawn {
                rows.push_fold(entry, turn.next_fold());
            }
        } else {
            let harness = reloaded_harness(&text);
            rows.push(Entry::User {
                text,
                time,
                images,
                harness,
            });
        }
    }

    /// The `HH:MM:SS` of a message's Unix-millisecond timestamp on this chat's clock. A timestamp
    /// the clock cannot represent shows the current time.
    pub(super) fn time_at(&self, millis: u64) -> String {
        time_label(self.zone, millis)
    }

    /// `millis` as `HH:MM` on the transcript's clock, the turn footer's clock.
    pub(super) fn minute_at(&self, millis: u64) -> String {
        let at = i64::try_from(millis)
            .ok()
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .unwrap_or_else(Utc::now);
        hm(self.zone, at)
    }
}
