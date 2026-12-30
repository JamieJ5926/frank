//! The text of a chat: the transcript messages as lines, and the asks they hold. Moved out of
//! `chat.rs` unchanged, to hold the bloat ratchet.

use std::collections::BTreeMap;

use frank_rpc::panel::Message;
use frank_rpc::panel::handover::{Piece, RoundRun, pieces};
use serde::Deserialize;
use serde_json::{Value, json};

/// How a reply ended, which decides whether it answers the line above it.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum End {
    /// His own line.
    Said,
    /// Frank goes on after it, such as with a tool.
    GoesOn,
    Finished,
    /// It failed or was stopped.
    Broke,
}

/// An answer to an `ask` question, as the page shows it: the question's title and what he said or
/// picked. The chat still receives the raw answer message unchanged.
#[derive(Clone)]
pub(super) struct Answer {
    pub(super) question: Option<String>,
    pub(super) said: String,
}

#[derive(Clone)]
pub(super) struct Line {
    pub(super) text: String,
    pub(super) at: u64,
    pub(super) end: End,
    pub(super) answer: Option<Answer>,
    /// The full text of a round Frank starts on its own; `text` is then the one line it shows as.
    pub(super) round: Option<String>,
    /// Whether this is a reply that answers a round, so a hand-over block in it shows as one line.
    /// `text` keeps the block as the model wrote it.
    pub(super) in_round: bool,
}

impl Line {
    /// The words for a place with nothing to open, such as a receipt: a hand-over block is left out,
    /// or is its one line when the reply says nothing else.
    pub(super) fn plain(&self) -> String {
        if !self.in_round {
            return self.text.clone();
        }
        let (words, parts) = cut(&self.text, false);
        match parts.first().and_then(|part| part["line"].as_str()) {
            Some(line) if words.is_empty() => line.to_owned(),
            _ => words,
        }
    }
}

/// A round's reply as the page draws it: the words around its hand-over block, and every part in
/// order. There are no parts when it holds no such block. `writing` also leaves out an end that may
/// still become one.
pub(super) fn cut(text: &str, writing: bool) -> (String, Vec<Value>) {
    let mut words = Vec::new();
    let mut parts = Vec::new();
    let mut handed = false;
    for piece in pieces(text, writing) {
        match piece {
            Piece::Text(text) => {
                let text = text.trim();
                if !text.is_empty() {
                    words.push(text);
                    parts.push(json!({"text": text}));
                }
            }
            Piece::Block(handover) => {
                handed = true;
                parts.push(json!({"line": handover.line(), "full": handover.readable()}));
            }
            // The page shows nothing for a block until it is whole.
            Piece::Writing => {}
        }
    }
    if !handed {
        parts.clear();
    }
    (words.join("\n\n"), parts)
}

/// Tells `run` of one transcript message. A message this build cannot read changes no round.
pub(super) fn see(run: &mut RoundRun, message: &Value) {
    if let Ok(message) = Message::deserialize(message) {
        run.see(&message);
    }
}

/// The text blocks of a message's content, which is a string or a list of blocks.
pub(super) fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// The `customType` of a round Frank starts on its own (`ASK_ROUND_TYPE` in `crates/frank-types/src/lib.rs`).
const ASK_ROUND_TYPE: &str = "ask-round";

/// The prefix and body forms of the message that answers an `ask` question. They are made in
/// `crates/frank-tools-lanes/src/tools/ask.rs` (`ANSWER_PREFIX`, `answer_message`, `single_text`,
/// `answer_body`, `line_text`) from `assets/text/tools-agent.toml` under `[tools.ask]`; the chat
/// itself still receives that message unchanged.
const ANSWER_PREFIX: &str = "Answer to question ";
const SELECTED_PREFIX: &str = "User selected: ";
const CUSTOM_INLINE: &str = "User provided custom input: ";
const CUSTOM_BLOCK: &str = "User provided custom input:";
const ANSWERS_HEADER: &str = "User answers:\n";
const NO_SELECTION: &str = "User did not select any options";
const CANCELLED: &str = "User cancelled the selection";
const OTHER_PREFIX: &str = "✎ ";
const OTHER_SEPARATOR: &str = " + ✎ ";

/// Reads the open ask an `ask` tool result holds: its call id and each question's id and title.
/// The result's `details` has the shape `crates/frank-tools-lanes/src/tools/ask.rs` writes
/// (`open_ask_details`: status, id and questions).
pub(super) fn take_ask(message: &Value, asks: &mut BTreeMap<String, Vec<(String, String)>>) {
    if message["role"] != "toolResult" || message["details"]["status"] != "open" {
        return;
    }
    let Some(id) = message["details"]["id"].as_str() else {
        return;
    };
    let questions: Vec<(String, String)> = message["details"]["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|question| {
            Some((
                question["id"].as_str()?.to_owned(),
                question["question"].as_str()?.to_owned(),
            ))
        })
        .collect();
    if !questions.is_empty() {
        asks.insert(id.to_owned(), questions);
    }
}

/// The asks held by the tool results in `messages`.
pub(super) fn asks_of(messages: &Value) -> BTreeMap<String, Vec<(String, String)>> {
    let mut asks = BTreeMap::new();
    for message in messages.as_array().into_iter().flatten() {
        take_ask(message, &mut asks);
    }
    asks
}

/// Takes apart the body of an answer message when it is one of the forms `answer_message` makes.
fn answer_of(text: &str, asks: &BTreeMap<String, Vec<(String, String)>>) -> Option<Answer> {
    let rest = text.strip_prefix(ANSWER_PREFIX)?;
    let (call_id, body) = rest.split_once(": ")?;
    let questions = asks.get(call_id);
    if let Some(lines) = body.strip_prefix(ANSWERS_HEADER) {
        let mut titles = Vec::new();
        let mut said = Vec::new();
        for line in lines.lines() {
            let (id, value) = line.split_once(": ")?;
            if let Some(title) = questions
                .and_then(|list| list.iter().find(|(asked, _)| asked == id))
                .map(|(_, title)| title.clone())
            {
                titles.push(title);
            }
            let words = line_words(value)?;
            if !words.is_empty() {
                said.push(words);
            }
        }
        if said.is_empty() {
            return None;
        }
        return Some(Answer {
            question: (!titles.is_empty()).then(|| titles.join("\n")),
            said: said.join("\n"),
        });
    }
    let said = single_words(body)?;
    let question = questions
        .and_then(|list| list.first())
        .map(|(_, title)| title.clone());
    Some(Answer { question, said })
}

/// One line of a `User answers:` body: `id: picked`, `id: ✎ custom`, `id: picked + ✎ custom`,
/// `id: []` or `id: (cancelled)`.
fn line_words(value: &str) -> Option<String> {
    if let Some((picked, custom)) = value.split_once(OTHER_SEPARATOR) {
        return Some(format!("{}\n{}", strip_multi(picked), custom.trim()));
    }
    if let Some(custom) = value.strip_prefix(OTHER_PREFIX) {
        return Some(custom.trim().to_owned());
    }
    if value == "[]" || value == "(cancelled)" {
        return Some(String::new());
    }
    Some(strip_multi(value).to_owned())
}

fn strip_multi(value: &str) -> &str {
    value
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(value)
}

/// The single question's answer body: `User selected: …`, `User provided custom input: …` (also
/// the block form's two-space-indented lines), both, or one of the no-selection/cancelled lines.
fn single_words(body: &str) -> Option<String> {
    if body == NO_SELECTION {
        return Some("No option selected".to_owned());
    }
    if body == CANCELLED {
        return Some("Cancelled".to_owned());
    }
    let mut lines = body.lines();
    let mut parts = Vec::new();
    while let Some(line) = lines.next() {
        if let Some(picked) = line.strip_prefix(SELECTED_PREFIX) {
            parts.push(picked.to_owned());
        } else if let Some(custom) = line.strip_prefix(CUSTOM_INLINE) {
            parts.push(custom.to_owned());
        } else if line == CUSTOM_BLOCK {
            let mut block = Vec::new();
            for rest in lines.by_ref() {
                block.push(rest.strip_prefix("  ").unwrap_or(rest));
            }
            parts.push(block.join("\n"));
        } else {
            return None;
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("\n"))
}

/// Whether a user message is a person's words. Frank also hands the model its agents' results and
/// its own notes as user messages; these are the ones the archive leaves out of what he typed
/// (`TYPED` in `crates/frank-archive/src/session_archive/asks.rs`).
pub(super) fn typed(text: &str) -> bool {
    const NOTES: [&str; 6] = [
        "<system",
        "<skill",
        "<advisory",
        "Background job",
        "Your session was interrupted",
        "The conversation history",
    ];
    !NOTES.iter().any(|note| text.starts_with(note))
        && !text.contains("<task-result")
        && !text.contains("<mail-pointers>")
}

/// One transcript message as a line, or `None` when it holds nothing anyone said. `in_round` says
/// whether a reply here answers a round.
pub(super) fn line_of(
    message: &Value,
    asks: &BTreeMap<String, Vec<(String, String)>>,
    in_round: bool,
) -> Option<Line> {
    let text = text_of(&message["content"]).trim().to_owned();
    let at = message["timestamp"].as_u64().unwrap_or_default();
    match message["role"].as_str()? {
        "user" if !text.is_empty() && typed(&text) => Some(Line {
            answer: answer_of(&text, asks),
            text,
            at,
            end: End::Said,
            round: None,
            in_round: false,
        }),
        "custom" if message["customType"] == ASK_ROUND_TYPE => Some(Line {
            text: message["details"]["line"].as_str()?.to_owned(),
            at,
            end: End::GoesOn,
            answer: None,
            round: Some(text),
            in_round: false,
        }),
        "assistant" => Some(Line {
            text,
            at,
            answer: None,
            round: None,
            in_round,
            end: match message["stopReason"].as_str() {
                Some("toolUse" | "pause" | "pending") => End::GoesOn,
                Some("error" | "aborted") => End::Broke,
                _ => End::Finished,
            },
        }),
        _ => None,
    }
}

/// The lines of `messages`. `run` is the round state before them, and holds the state after them when
/// this returns.
pub(super) fn lines_of_with(
    messages: &Value,
    asks: &BTreeMap<String, Vec<(String, String)>>,
    run: &mut RoundRun,
) -> Vec<Line> {
    messages
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|message| {
            see(run, message);
            line_of(message, asks, run.open())
        })
        .collect()
}

/// The lines of one page of a transcript, which starts inside a round when `round` says so.
pub(super) fn lines_of(messages: &Value, round: bool) -> Vec<Line> {
    let asks = asks_of(messages);
    lines_of_with(messages, &asks, &mut RoundRun::starting(round))
}
