//! The words of a research piece: what a search and a topic compare, the cleaned titles and answers, and the masking
//! of private values.

use chrono::NaiveDate;

/// The lower-case words of `text`: letters and digits, split at everything else.
pub fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The words of `text` in lower case, joined by single spaces.
pub fn norm(text: &str) -> String {
    words(text).join(" ")
}

/// Each whitespace-separated token of `text` passed through `f`, which gives its replacement or `None` to keep it.
/// The whitespace between tokens stays as it is.
pub fn map_tokens(text: &str, mut f: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let separator = rest.len() - rest.trim_start().len();
        out.push_str(&rest[..separator]);
        rest = &rest[separator..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..end];
        out.push_str(&f(token).unwrap_or_else(|| token.to_owned()));
        rest = &rest[end..];
    }
    out
}

/// `token` without the punctuation around it.
pub fn core(token: &str) -> &str {
    token.trim_matches(|c: char| !c.is_alphanumeric())
}

/// `text` with the private values hidden: email addresses, keys (`sk-`, `ghp_`, `gho_`, `github_pat_`, `AIza`,
/// `xox?-`, a JSON web token) and a long value after `Bearer`.
pub fn mask(text: &str) -> String {
    let mut after_bearer = false;
    map_tokens(text, |token| {
        let core = core(token);
        let bearer = std::mem::replace(&mut after_bearer, core.eq_ignore_ascii_case("Bearer"));
        if core.is_empty() {
            None
        } else if is_address(core) {
            Some(token.replacen(core, "(address hidden)", 1))
        } else if is_key(core) || (bearer && core.len() >= 20) {
            Some(token.replacen(core, "(key hidden)", 1))
        } else {
            None
        }
    })
}

fn is_address(core: &str) -> bool {
    core.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && domain.contains('.')
            && !domain.contains('@')
            && !domain.starts_with('.')
    })
}

fn is_key(core: &str) -> bool {
    const PREFIXES: [&str; 10] = [
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "AIza",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "xoxs-",
    ];
    core.len() >= 20
        && (PREFIXES.iter().any(|prefix| core.starts_with(prefix))
            || (core.starts_with("eyJ") && core.matches('.').count() == 2))
}

/// `text` without lane numbers (`lane-example`, or `lane` then a number) and commit ids.
pub fn drop_ids(text: &str) -> String {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut kept = Vec::with_capacity(tokens.len());
    let mut at = 0;
    while at < tokens.len() {
        let token = core(tokens[at]);
        if token.eq_ignore_ascii_case("lane")
            && tokens.get(at + 1).is_some_and(|next| is_number(core(next)))
        {
            at += 2;
        } else if is_lane(token) || is_commit(token) {
            at += 1;
        } else {
            kept.push(tokens[at]);
            at += 1;
        }
    }
    kept.join(" ")
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn is_lane(text: &str) -> bool {
    text.get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("lane-"))
        && is_number(&text[5..])
}

/// A hex word of 7 to 40 characters with a digit in it: a commit id.
fn is_commit(text: &str) -> bool {
    (7..=40).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_hexdigit())
        && text.bytes().any(|b| b.is_ascii_digit())
}

/// A hex word of 7 or more characters, the start of a commit id (`READY <sha>`).
fn is_sha(text: &str) -> bool {
    text.len() >= 7 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `YYYY-MM-DD` as the whole of `text`.
pub fn is_date(text: &str) -> bool {
    text.len() == 10
        && text.bytes().enumerate().all(|(at, b)| {
            if at == 4 || at == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
}

/// The first `YYYY-MM-DD` in `text` that is a real day.
pub fn date_in(text: &str) -> Option<String> {
    (0..text.len()).find_map(|at| {
        text.get(at..at + 10)
            .filter(|word| is_date(word) && NaiveDate::parse_from_str(word, "%Y-%m-%d").is_ok())
            .map(str::to_owned)
    })
}

/// `text` without the dates in it.
fn drop_dates(text: &str) -> String {
    text.split_whitespace()
        .filter(|token| !is_date(core(token)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A file or folder name as words: the `.md` or `.html` extension and the dates gone, dashes and underscores as
/// spaces, a space where a capital starts a word, and the first letter upper case.
pub fn readable_name(name: &str) -> String {
    let stem = match name.rsplit_once('.') {
        Some((stem, ext)) if matches!(ext.to_ascii_lowercase().as_str(), "md" | "html") => stem,
        _ => name,
    };
    let mut out = String::new();
    let mut rest = stem;
    while let Some(c) = rest.chars().next() {
        if rest.get(..10).is_some_and(is_date) {
            rest = &rest[10..];
            continue;
        }
        let previous = out.chars().last();
        if c.is_uppercase() && previous.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit()) {
            out.push(' ');
        }
        out.push(if c == '-' || c == '_' { ' ' } else { c });
        rest = &rest[c.len_utf8()..];
    }
    let joined = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = joined.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A title as shown: a leading `Report:` gone, the dates, lane numbers and commit ids dropped, the private values
/// hidden, and the markdown marks removed.
pub fn title_text(raw: &str) -> String {
    let text = raw.trim();
    let text = text
        .get(..7)
        .filter(|prefix| prefix.eq_ignore_ascii_case("report:"))
        .map_or(text, |_| text[7..].trim_start());
    let text = drop_dates(&drop_ids(text));
    mask(&plain(&text))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

const GENERIC: [&str; 17] = [
    "report",
    "findings",
    "verdict",
    "answer",
    "summary",
    "notes",
    "readme",
    "pass",
    "ready",
    "result",
    "results",
    "overview",
    "conclusion",
    "status",
    "index",
    "question and answer",
    "every finding",
];

/// A heading that says nothing about the piece: `Report`, `Findings`, `PASS` and the like.
pub fn generic(title: &str) -> bool {
    let title = title.trim().trim_end_matches(':').trim();
    GENERIC.iter().any(|word| title.eq_ignore_ascii_case(word))
}

/// Whether most of the words of `text` are paths, code or commit ids.
pub fn mostly_noise(text: &str) -> bool {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let noise = tokens
        .iter()
        .copied()
        .filter(|token| {
            token.contains('/')
                || token.contains('\\')
                || token.contains('`')
                || is_commit(core(token))
                || is_lane(core(token))
        })
        .count();
    tokens.is_empty() || noise * 2 >= tokens.len()
}

/// `text` without the markdown marks `*`, `` ` ``, `[` and `]`, in one pass that does not read any part twice. A link
/// `[label](target)` is its label alone: its target is a path or address, and left after the marks were dropped it read
/// as a stray word. A code span (a backtick run, its body up to the next run of the same length) keeps its body as it
/// is, brackets and all, and a backtick run with no close is a plain mark.
pub fn plain(text: &str) -> String {
    let pieces = pieces(text);
    let square = pair_up(&pieces, '[', ']');
    let round = pair_up(&pieces, '(', ')');
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < pieces.len() {
        match pieces[at] {
            Piece::Code(body) => out.push_str(body),
            Piece::Char(']')
                if square[at] != NONE
                    && pieces.get(at + 1) == Some(&Piece::Char('('))
                    && round[at + 1] != NONE =>
            {
                at = round[at + 1] + 1;
                continue;
            }
            Piece::Char(c) if !matches!(c, '*' | '[' | ']') => out.push(c),
            Piece::Char(_) => {}
        }
        at += 1;
    }
    out
}

/// One piece of text for `plain`: the body of a code span, or one character outside code.
#[derive(PartialEq)]
enum Piece<'a> {
    Code(&'a str),
    Char(char),
}

/// `text` cut into pieces. A backtick run opens a code span that closes at the next run of the same length; a run with
/// no such close is dropped.
fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c != '`' {
            out.push(Piece::Char(c));
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let run = rest.len() - rest.trim_start_matches('`').len();
        let body = &rest[run..];
        match close_run(body, run) {
            Some((body_end, after)) => {
                out.push(Piece::Code(&body[..body_end]));
                rest = &body[after..];
            }
            None => rest = body,
        }
    }
    out
}

/// The offset of the next backtick run of exactly `run` backticks in `text`, and the offset just past it.
fn close_run(text: &str, run: usize) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(at) = text[from..].find('`') {
        let start = from + at;
        let len = text[start..].len() - text[start..].trim_start_matches('`').len();
        if len == run {
            return Some((start, start + len));
        }
        from = start + len;
    }
    None
}

const NONE: usize = usize::MAX;

/// For each `open` piece, the index of the `close` piece that matches it, and the reverse; `NONE` where unmatched.
fn pair_up(pieces: &[Piece], open: char, close: char) -> Vec<usize> {
    let mut pair = vec![NONE; pieces.len()];
    let mut stack = Vec::new();
    for (at, piece) in pieces.iter().enumerate() {
        match piece {
            Piece::Char(c) if *c == open => stack.push(at),
            Piece::Char(c) if *c == close => {
                if let Some(start) = stack.pop() {
                    pair[start] = at;
                    pair[at] = start;
                }
            }
            _ => {}
        }
    }
    pair
}

const ANSWER_PREFIXES: [&str; 6] = [
    "answer:",
    "summary:",
    "verdict:",
    "conclusion:",
    "result:",
    "tl;dr:",
];

/// An answer as shown: the status words and the answer label dropped from its front, the ids dropped, the private
/// values hidden, the markdown marks removed, and cut at a word at about 220 characters.
pub fn answer_text(raw: &str) -> String {
    answer_of_plain(&plain(raw))
}

/// `answer_text` for text that is `plain` already: the same answer, with no second clean of its marks.
pub fn answer_of_plain(plain: &str) -> String {
    let tokens: Vec<&str> = plain.split_whitespace().collect();
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        if *token == "PASS" {
            at += 1;
        } else if *token == "READY" {
            at += 1;
            if tokens.get(at).is_some_and(|next| is_sha(next)) {
                at += 1;
            }
        } else if ANSWER_PREFIXES.contains(&token.to_ascii_lowercase().as_str()) {
            at += 1;
        } else {
            break;
        }
    }
    let text = drop_ids(&tokens[at..].join(" "));
    cut(&mask(&text), 220)
}

/// `text` cut at a word at about `max` characters.
pub fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max).collect();
    match head.rfind(char::is_whitespace) {
        Some(at) => head[..at].trim_end().to_owned(),
        None => head,
    }
}
