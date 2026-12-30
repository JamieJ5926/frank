//! The closing-question check of the todo reminder: a reply that hands control back to the user
//! (a question, or an instruction the user must answer) gets no stop-time reminder.
//!
//! Source: packages/coding-agent/src/session/todo-tracker.ts lines 29-68 (patterns) and 392-527
//! (`closingAsk`, `isAwaitingUserAnswer`, `assistantText` and their helpers) at reference repository 1c291b87e4.
//! The donor's JavaScript patterns use lookbehind, lookahead and backreferences, which the `regex`
//! crate does not support. They are rewritten as: a char scan for `SENTENCE_BREAK_RE`, a second
//! test for the lookahead in `LEADING_CONNECTIVE_RE`, and one alternative per delimiter where a
//! backreference was used (`INLINE_EMPHASIS_RE`, `WRAPPED_EMPHASIS_RE`).

use std::sync::LazyLock;

use frank_types::{AssistantContent, AssistantMessage};
use regex::Regex;

static MARKDOWN_PROMPT_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:>\s*)?(?:(?:[-*+]|\d+[.)])\s+)*").expect("static pattern is valid")
});
static PROMPT_LABEL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:q(?:uestion)?|ask)\s*\d*\s*[:.)-]\s*").expect("static pattern is valid")
});
// The donor's `(\*\*|__)(.*?)\1`, one alternative per delimiter; both forms yield group 1 or 2.
static INLINE_EMPHASIS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\*\*(.*?)\*\*|__(.*?)__").expect("static pattern is valid"));
static OPTION_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[-*+]|\d+[.)])\s+\S").expect("static pattern is valid"));
static RECOMMENDATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:i(?:'d| would)?\s+recommend|(?:my\s+)?recommendation)\b")
        .expect("static pattern is valid")
});
static CHOICE_CONFIRMATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:go|proceed|continue|stick)\s+with\b").expect("static pattern is valid")
});
static QUESTION_PROMPT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:what|which|when|where|why|how|who|whom|whose|do|does|did|can|could|would|will|should|is|are|am|may|shall)\b",
    )
    .expect("static pattern is valid")
});
static USER_DIRECTED_PROMPT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:you|your|we|our)\b").expect("static pattern is valid"));
static ADDRESSEE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:you|your)\b").expect("static pattern is valid"));
// Imperatives ("tell me", "message me") and conditional permission ("If you confirm, I'll…").
static USER_RESPONSE_CUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:please\s+)?(?:confirm|reply|choose|pick|decide|advise|answer|approve)\b|^(?:please\s+)?(?:let\s+me\s+know|(?:tell|message|ping)\s+me)\b|^(?:if|once|when)\s+you\s+(?:confirm|approve|agree|allow|okay|ok|give)\b",
    )
    .expect("static pattern is valid")
});
// The donor's connective, without its lookahead; `LEADING_CUE_RE` is the lookahead's pattern.
static LEADING_CONNECTIVE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:and|or|so|then|also|otherwise|alternatively|separately|finally)\b,?\s*")
        .expect("static pattern is valid")
});
static LEADING_CUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:please\b|let\s+me\s+know\b|(?:tell|message|ping)\s+me\b|(?:if|once|when)\s+you\b)")
        .expect("static pattern is valid")
});
static NON_ASCII_TEXT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\x00-\x7F]").expect("static pattern is valid"));
// The donor's `^(\*\*\*|\*\*|\*|___|__|_)([\s\S]+)\1$`, one alternative per delimiter. The inner
// text is in whichever group matched; the other five are empty.
static WRAPPED_EMPHASIS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\*\*\*([\s\S]+)\*\*\*|\*\*([\s\S]+)\*\*|\*([\s\S]+)\*|___([\s\S]+)___|__([\s\S]+)__|_([\s\S]+)_)$")
        .expect("static pattern is valid")
});
static TRAILING_PUNCT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.!?。！？]+$").expect("static pattern is valid"));
static TRAILING_QUESTION_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[?？]\s*$").expect("static pattern is valid"));
static PARAGRAPH_BREAK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\r?\n\s*\r?\n").expect("static pattern is valid"));

struct PromptLine {
    text: String,
    had_prompt_label: bool,
}

/// How a closing span hands control back, strongest first: `Cue` instructs the user
/// ("tell me…", "If you confirm, I'll…") and no later prose can answer it; `Request` asks outright
/// (labelled, user-addressed, or non-English question) but the agent may still answer it itself;
/// `Question` is only question-shaped ("What's next?") and may be a heading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosingAsk {
    None,
    Question,
    Request,
    Cue,
}

/// The text blocks of `message`, joined by newlines and trimmed.
pub fn assistant_text(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|content| match content {
            AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// Whether a reply's text hands control back to the user: its last paragraph closes on a question
/// or an instruction, or a question before a one-line closing note is still open.
pub fn closing_question(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let paragraphs: Vec<&str> = PARAGRAPH_BREAK_RE.split(text).collect();
    let last_paragraph = paragraphs.last().map_or("", |paragraph| paragraph.trim());
    if closing_ask(last_paragraph) != ClosingAsk::None {
        return true;
    }
    // A one-line closing note ("Repository unchanged, no commits.") does not withdraw an
    // instruction in the paragraph before it. A question there may be self-answered by that note
    // ("Do you need…?\n\nNo, …"), so it does not count.
    let previous_paragraph = match paragraphs.len() {
        len if len >= 2 => paragraphs[len - 2].trim(),
        _ => "",
    };
    if !previous_paragraph.is_empty()
        && !last_paragraph.contains('\n')
        && !OPTION_LINE_RE.is_match(last_paragraph)
        && closing_ask(previous_paragraph) == ClosingAsk::Cue
    {
        return true;
    }

    // Options and a recommendation do not answer the question on the user's behalf.
    // Stop at other prose so self-answered questions still allow unfinished work to resume.
    let mut option_count = 0;
    let mut has_recommendation = false;
    for line in text.split('\n').rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if OPTION_LINE_RE.is_match(line) {
            option_count += 1;
            continue;
        }
        let candidate = prompt_line(line);
        if option_count > 0 {
            return option_count >= 2
                && is_question_prompt_line(line)
                && (has_recommendation
                    || candidate.had_prompt_label
                    || USER_DIRECTED_PROMPT_RE.is_match(&candidate.text)
                    || CHOICE_CONFIRMATION_RE.is_match(&candidate.text));
        }
        if RECOMMENDATION_RE.is_match(&candidate.text) {
            has_recommendation = true;
            continue;
        }
        return false;
    }
    false
}

fn prompt_line(line: &str) -> PromptLine {
    let stripped = INLINE_EMPHASIS_RE.replace_all(line.trim(), "$1$2");
    let without_markdown_prefix = MARKDOWN_PROMPT_PREFIX_RE
        .replace(stripped.trim(), "")
        .trim()
        .to_owned();
    let without_prompt_label = PROMPT_LABEL_RE
        .replace(&without_markdown_prefix, "")
        .trim()
        .to_owned();
    let without_emphasis = WRAPPED_EMPHASIS_RE
        .replace(&without_prompt_label, "$1$2$3$4$5$6")
        .trim()
        .to_owned();
    PromptLine {
        text: without_emphasis,
        had_prompt_label: without_prompt_label != without_markdown_prefix,
    }
}

fn is_question_prompt_line(line: &str) -> bool {
    let candidate = prompt_line(line);
    if !TRAILING_QUESTION_RE.is_match(&candidate.text) {
        return false;
    }
    candidate.had_prompt_label
        || QUESTION_PROMPT_RE.is_match(&candidate.text)
        || CHOICE_CONFIRMATION_RE.is_match(&candidate.text)
        || USER_DIRECTED_PROMPT_RE.is_match(&candidate.text)
        || NON_ASCII_TEXT_RE.is_match(&candidate.text)
}

/// The donor strips a connective only when a cue follows it; the lookahead is the second test.
fn strip_leading_connective(text: &str) -> &str {
    match LEADING_CONNECTIVE_RE.find(text) {
        Some(connective) if LEADING_CUE_RE.is_match(&text[connective.end()..]) => {
            &text[connective.end()..]
        }
        _ => text,
    }
}

fn is_response_cue_line(line: &str) -> bool {
    let prompt = prompt_line(line).text;
    let unpunctuated = TRAILING_PUNCT_RE.replace(&prompt, "");
    USER_RESPONSE_CUE_RE.is_match(strip_leading_connective(&unpunctuated).trim())
}

/// Splits a line into sentences: after a run of whitespace that follows `.`, `!`, `?` or `…`, and
/// directly after each `。`, `！` or `？`. Empty pieces are dropped, as the donor's `filter(Boolean)`.
fn split_sentences(line: &str) -> Vec<&str> {
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut chars = line.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        let end = index + ch.len_utf8();
        if matches!(ch, '。' | '！' | '？') {
            pieces.push(&line[start..end]);
            start = end;
        } else if matches!(ch, '.' | '!' | '?' | '…')
            && chars.peek().is_some_and(|&(_, next)| next.is_whitespace())
        {
            pieces.push(&line[start..end]);
            while chars.peek().is_some_and(|&(_, next)| next.is_whitespace()) {
                chars.next();
            }
            start = chars.peek().map_or(line.len(), |&(next, _)| next);
        }
    }
    pieces.push(&line[start..]);
    pieces.retain(|piece| !piece.is_empty());
    pieces
}

/// The last two sentences of the prose lines closing `paragraph`; a list item ends the walk.
fn closing_sentences(paragraph: &str) -> Vec<&str> {
    let mut sentences: Vec<&str> = Vec::new();
    for line in paragraph.split('\n').rev() {
        if sentences.len() >= 2 {
            break;
        }
        let line = line.trim();
        if OPTION_LINE_RE.is_match(line) {
            break;
        }
        let line_sentences = split_sentences(line);
        // The donor's `slice(sentences.length - 2)`: the last `2 - len` sentences of the line.
        let take = 2 - sentences.len();
        let tail_start = line_sentences.len().saturating_sub(take);
        let mut next = line_sentences[tail_start..].to_vec();
        next.append(&mut sentences);
        sentences = next;
    }
    sentences
}

fn closing_ask(paragraph: &str) -> ClosingAsk {
    let last_line = paragraph[paragraph.rfind('\n').map_or(0, |index| index + 1)..].trim();
    let sentences = closing_sentences(paragraph);
    let mut asks = vec![ask_of(last_line)];
    if let Some(last) = sentences.last().copied() {
        asks.push(ask_of(last));
    }
    // No lexicon recognizes a non-English follow-up ("…? Отдельно скажите, …"), and none
    // recognizes a non-English self-answer either; an open request is the costlier miss.
    let foreign_question = sentences.len() == 2
        && NON_ASCII_TEXT_RE.is_match(sentences[0])
        && is_question_prompt_line(sentences[0]);
    if asks.contains(&ClosingAsk::Cue) {
        return ClosingAsk::Cue;
    }
    if foreign_question || asks.contains(&ClosingAsk::Request) {
        return ClosingAsk::Request;
    }
    if asks.contains(&ClosingAsk::Question) {
        ClosingAsk::Question
    } else {
        ClosingAsk::None
    }
}

fn ask_of(span: &str) -> ClosingAsk {
    if is_response_cue_line(span) {
        return ClosingAsk::Cue;
    }
    if !is_question_prompt_line(span) {
        return ClosingAsk::None;
    }
    let candidate = prompt_line(span);
    if candidate.had_prompt_label
        || ADDRESSEE_RE.is_match(&candidate.text)
        || NON_ASCII_TEXT_RE.is_match(&candidate.text)
    {
        ClosingAsk::Request
    } else {
        ClosingAsk::Question
    }
}

