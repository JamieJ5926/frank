//! The round hand-over: the `json` block a goal or ask round ends its reply with. It is read here
//! into a typed `Handover`, and the chat draws it as one line that opens to readable text.
//!
//! Source: crates/frank-runtime/src/goal.rs (the block reader and its schema, moved here so every
//! renderer reads the block the same way). The one-line and readable forms, `pieces` and `RoundRun`
//! are new code.

use serde::Deserialize;

use crate::{Message, UserMessageContent};

/// The fence a round's hand-over sits in. Only the last such block of a reply is read.
pub const FENCE: &str = "```";

/// The keys a hand-over block may name. A block whose first key is none of these is not one.
const KEYS: [&str; 6] = ["done", "summary", "next_steps", "evidence", "blocked", "wait_minutes"];

/// The words a hand-over's one line quotes before it is cut.
const LINE_WORDS: usize = 10;

/// Why a reply held no hand-over the schema accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffError {
    /// The reply carries no `json` fence at all.
    Missing,
    /// The fence holds something that is not a JSON object.
    Json(String),
    /// The object is JSON but not the handoff schema.
    Schema(String),
}

impl std::fmt::Display for HandoffError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HandoffError::Missing => formatter.write_str("the reply carried no json handoff block"),
            HandoffError::Json(reason) => write!(formatter, "the handoff is not JSON: {reason}"),
            HandoffError::Schema(reason) => {
                write!(formatter, "the handoff does not match: {reason}")
            }
        }
    }
}

/// The wire shape a hand-over must have. Unknown keys are refused, so a misspelled `done` is a
/// schema error rather than a goal that silently never ends.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHandoff {
    done: bool,
    summary: String,
    next_steps: Vec<String>,
    #[serde(default)]
    evidence: Option<String>,
    #[serde(default)]
    blocked: Option<String>,
    #[serde(default)]
    wait_minutes: Option<u64>,
}

/// A round's hand-over, read and checked. The text is trimmed; a blank `evidence` or `blocked` is absent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handover {
    pub done: bool,
    pub summary: String,
    pub next_steps: Vec<String>,
    pub evidence: Option<String>,
    pub blocked: Option<String>,
    /// A plan round's: `0` says a row can be worked now, more is the minutes to a time it waits on.
    pub wait_minutes: Option<u64>,
}

/// Reads the body of a hand-over block and checks it against the schema.
pub fn read(block: &str) -> Result<Handover, HandoffError> {
    let raw: RawHandoff =
        serde_json::from_str(block).map_err(|error| HandoffError::Json(error.to_string()))?;
    let summary = raw.summary.trim();
    if summary.is_empty() {
        return Err(HandoffError::Schema("summary is empty".to_owned()));
    }
    if raw.next_steps.iter().any(|step| step.trim().is_empty()) {
        return Err(HandoffError::Schema(
            "next_steps holds an empty step".to_owned(),
        ));
    }
    if !raw.done && raw.next_steps.is_empty() {
        return Err(HandoffError::Schema(
            "next_steps is empty while done is false".to_owned(),
        ));
    }
    Ok(Handover {
        done: raw.done,
        summary: summary.to_owned(),
        next_steps: raw
            .next_steps
            .into_iter()
            .map(|step| step.trim().to_owned())
            .collect(),
        evidence: non_blank(raw.evidence),
        blocked: non_blank(raw.blocked),
        wait_minutes: raw.wait_minutes,
    })
}

impl Handover {
    /// The one line the chat shows for this hand-over: what it waits on, else what it finished, else
    /// what is still to do. The text is the first words of the summary or the blocked input.
    pub fn line(&self) -> String {
        let (lead, text) = match (&self.blocked, self.done) {
            (Some(blocked), _) => ("Frank is waiting on you: ", blocked.as_str()),
            (None, true) => ("Frank finished: ", self.summary.as_str()),
            (None, false) => ("Frank has more to do: ", self.summary.as_str()),
        };
        format!("{lead}{}", first_words(text, LINE_WORDS))
    }

    /// The chat's closed row and how many further next steps it stands for: the question it waits
    /// on, else the first sentence of what it finished, else the first next step.
    pub fn chat_line(&self) -> (String, usize) {
        match (&self.blocked, self.done) {
            (Some(blocked), _) => (format!("Needs you: {blocked}"), 0),
            (None, true) => (format!("Done: {}", first_sentence(&self.summary)), 0),
            (None, false) => (
                format!(
                    "Next: {}",
                    self.next_steps.first().map_or("", String::as_str)
                ),
                self.next_steps.len().saturating_sub(1),
            ),
        }
    }

    /// What the chat's open row shows, as markdown: the question it waits on, the summary and the
    /// numbered next steps, with no field names.
    pub fn chat_body(&self) -> String {
        let mut paragraphs = Vec::with_capacity(3);
        if let Some(blocked) = &self.blocked {
            paragraphs.push(format!("Needs you: {blocked}"));
        }
        paragraphs.push(self.summary.clone());
        if !self.next_steps.is_empty() {
            paragraphs.push(numbered_list(&self.next_steps));
        }
        paragraphs.join("\n\n")
    }

    /// The hand-over as plain text: paragraphs one blank line apart, with the empty fields left out.
    pub fn readable(&self) -> String {
        let mut paragraphs = vec![
            format!("Finished: {}", if self.done { "yes" } else { "not yet" }),
            self.summary.clone(),
        ];
        if !self.next_steps.is_empty() {
            paragraphs.push("Next steps:".to_owned());
            paragraphs.push(numbered_list(&self.next_steps));
        }
        if let Some(blocked) = &self.blocked {
            paragraphs.push(format!("Waiting on you: {blocked}"));
        }
        if let Some(evidence) = &self.evidence {
            paragraphs.push(format!("Evidence: {evidence}"));
        }
        paragraphs.join("\n\n")
    }
}

/// The trimmed text, or `None` when it is absent or blank.
fn non_blank(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The first `count` words of `text`, joined by one space, with `…` when more words follow.
fn first_words(text: &str, count: usize) -> String {
    let mut words = text.split_whitespace();
    let mut first = words.by_ref().take(count).collect::<Vec<_>>().join(" ");
    if words.next().is_some() {
        first.push('…');
    }
    first
}

/// The text up to its first sentence end: a `.`, `!` or `?` before a space, or the first line break.
fn first_sentence(text: &str) -> &str {
    let mut chars = text.char_indices().peekable();
    while let Some((at, character)) = chars.next() {
        match character {
            '\n' => return text[..at].trim_end(),
            '.' | '!' | '?' if chars.peek().is_some_and(|(_, next)| next.is_whitespace()) => {
                return &text[..at + 1];
            }
            _ => {}
        }
    }
    text
}

fn numbered_list(steps: &[String]) -> String {
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| numbered(index + 1, step))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One numbered step. Its continuation lines sit three spaces in, under the step's text.
fn numbered(number: usize, step: &str) -> String {
    let mut lines = step.lines();
    let mut item = format!("{number}. {}", lines.next().unwrap_or_default());
    for line in lines {
        item.push('\n');
        if !line.trim().is_empty() {
            item.push_str("   ");
            item.push_str(line);
        }
    }
    item
}

/// Where a hand-over block sits in its reply.
struct Span<'a> {
    /// The byte offset of its opening fence.
    at: usize,
    /// The byte offset just past its closing fence, or the end of the reply when it is open.
    end: usize,
    /// Whether a closing fence was found.
    closed: bool,
    /// The trimmed body between the fences.
    body: &'a str,
}

/// The last ```` ```json ```` block of `text`, found the way the goal reader always found it: every
/// fence opens a block, and a `json` one runs to the next fence or to the end of the reply.
fn last_span(text: &str) -> Option<Span<'_>> {
    let mut found = None;
    let mut from = 0;
    while let Some(at) = text[from..].find(FENCE).map(|offset| from + offset) {
        let info_start = at + FENCE.len();
        let Some(info_len) = text[info_start..].find('\n') else {
            break;
        };
        let body_start = info_start + info_len + 1;
        if text[info_start..info_start + info_len].trim() == "json" {
            let (body_end, end, closed) = match text[body_start..].find(FENCE) {
                Some(close) => (body_start + close, body_start + close + FENCE.len(), true),
                None => (text.len(), text.len(), false),
            };
            found = Some(Span {
                at,
                end,
                closed,
                body: text[body_start..body_end].trim(),
            });
        }
        from = body_start;
    }
    found
}

/// The body of the last hand-over block in `text`, trimmed; `None` when the reply holds none or its
/// last one is empty. The closing fence may be absent, because a reply cut short still carries what
/// the model wrote.
pub fn last_block(text: &str) -> Option<&str> {
    last_span(text)
        .map(|span| span.body)
        .filter(|body| !body.is_empty())
}

/// One part of a reply as it is drawn: text, the hand-over block, or the place of a hand-over that
/// is still being written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece<'a> {
    Text(&'a str),
    Block(Handover),
    Writing,
}

/// The parts of `text`. Its last hand-over block, when it reads, is a `Block` and the text around it
/// stays `Text`; a reply with no such block is one `Text`. With `writing`, the tail that may still
/// become a hand-over block is left out: a fence being typed, and an open block whose first key may
/// yet be a hand-over key. Once that key is whole, the open block is a `Writing` part.
pub fn pieces(text: &str, writing: bool) -> Vec<Piece<'_>> {
    let Some(span) = last_span(text) else {
        return plain(text, writing);
    };
    if writing && !span.closed {
        if !may_be_handover(span.body) {
            return plain(text, writing);
        }
        let mut pieces: Vec<Piece<'_>> =
            text_piece(text[..span.at].trim_end()).into_iter().collect();
        if first_key(span.body).is_some_and(|(_, whole)| whole) {
            pieces.push(Piece::Writing);
        }
        return pieces;
    }
    let Ok(handover) = read(span.body) else {
        return plain(text, writing);
    };
    let mut pieces = Vec::with_capacity(3);
    pieces.extend(text_piece(text[..span.at].trim_end()));
    pieces.push(Piece::Block(handover));
    let cut = if writing {
        held_tail(text, span.end)
    } else {
        text.len()
    };
    pieces.extend(text_piece(without_leading_blank_lines(
        &text[span.end..cut],
    )));
    pieces
}

/// The pieces of a reply with no hand-over block to draw: the whole text, less the tail `writing` holds.
fn plain(text: &str, writing: bool) -> Vec<Piece<'_>> {
    if !writing {
        return vec![Piece::Text(text)];
    }
    text_piece(&text[..held_tail(text, 0)])
        .into_iter()
        .collect()
}

/// `text` as a piece, or nothing when it is blank.
fn text_piece(text: &str) -> Option<Piece<'_>> {
    (!text.trim().is_empty()).then_some(Piece::Text(text))
}

/// Whether an open block with this body may still become a hand-over: its body is empty, or it is an
/// object whose first key is a hand-over key or the start of one.
fn may_be_handover(body: &str) -> bool {
    match body.strip_prefix('{') {
        None => body.is_empty(),
        Some(rest) => rest.trim_start().is_empty() || first_key(body).is_some(),
    }
}

/// The first key of the object `body` opens, when it is a hand-over key or the start of one, and
/// whether its closing quote has arrived.
fn first_key(body: &str) -> Option<(&str, bool)> {
    let key = body.strip_prefix('{')?.trim_start().strip_prefix('"')?;
    match key.find('"') {
        Some(end) => KEYS.contains(&&key[..end]).then(|| (&key[..end], true)),
        None => KEYS
            .iter()
            .any(|known| known.starts_with(key))
            .then_some((key, false)),
    }
}

/// Where the tail that `writing` holds starts in `text`, or `text.len()` when it holds none. Only the
/// last line counts, and a last line that starts before `from` lies inside a block already read.
fn held_tail(text: &str, from: usize) -> usize {
    let line_start = text.rfind('\n').map_or(0, |at| at + 1);
    if line_start < from {
        return text.len();
    }
    let tail = text[line_start..].trim_start();
    let partial = match tail.strip_prefix(FENCE) {
        Some(info) => "json".starts_with(info.trim()),
        None => matches!(tail.len(), 1 | 2) && tail.bytes().all(|byte| byte == b'`'),
    };
    if partial { line_start } else { text.len() }
}

/// `text` without the blank lines before its first line of content.
fn without_leading_blank_lines(text: &str) -> &str {
    let mut rest = text;
    loop {
        match rest.find('\n') {
            Some(end) if rest[..end].trim().is_empty() => rest = &rest[end + 1..],
            _ => return rest,
        }
    }
}

/// Tracks whether a chat's round is open as its messages are read in order. A round opens on its
/// prompt, and it closes on the first user message that follows a reply which ends its turn.
#[derive(Debug, Clone, Copy, Default)]
pub struct RoundRun {
    open: bool,
    ended: bool,
}

impl RoundRun {
    /// A tracker for a transcript whose first message falls in a round that is `open` or not.
    pub fn starting(open: bool) -> Self {
        Self { open, ended: false }
    }

    /// Whether a round is open now.
    pub fn open(&self) -> bool {
        self.open
    }

    /// Reads the next message of the transcript.
    pub fn see(&mut self, message: &Message) {
        if message.is_ask_round() || is_round_prompt(message) {
            self.open = true;
            self.ended = false;
            return;
        }
        match message {
            Message::Assistant(reply) => self.ended = reply.stop_reason.ends_turn(),
            Message::User(_) => {
                if self.ended {
                    self.open = false;
                }
                self.ended = false;
            }
            _ => {}
        }
    }
}

/// Whether `message` is a round prompt the user did not type: an ask round stored before it had a
/// role of its own, or a /goal round. The stored text can start with the recall block or a hook's
/// context, so the wording counts wherever it sits. It is `assets/texts/ask_round.md` and
/// `assets/texts/goal_round.md`; the archive's `ask_round!` test in `frank-archive` matches the ask one.
fn is_round_prompt(message: &Message) -> bool {
    let Message::User(user) = message else {
        return false;
    };
    let UserMessageContent::Text(text) = &user.content else {
        return false;
    };
    (text.contains("Going on with: ")
        && text.contains("This chat carries one ask from the user until it is done"))
        || (text.contains("Goal mode, round ")
            && text.contains("End every round with exactly one fenced json block"))
}
