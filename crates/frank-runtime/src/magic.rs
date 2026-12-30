//! Magic keywords: standalone lowercase prose words in a user prompt that raise the turn's
//! thinking level and append a hidden instruction the model reads for that turn.
//!
//! A word only counts as prose. An occurrence inside a fenced code block, an inline code span or
//! an HTML/XML element is masked before matching, so writing about `orchestrate()` in a prompt
//! changes nothing. The input box highlights the same ranges, from [`ranges`].
//!
//! Source: reference repository `packages/tui/src/prompt/markdown-prose.ts` (masking and boundaries) and
//! `packages/coding-agent/src/modes/magic-keywords.ts` (one word table with its effects), at
//! the upstream copy.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use frank_types::ThinkingLevel;

use frank_settings::magic::MagicKeywordsSettings;

/// What the magic keywords of one prompt do to its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effects {
    /// The prompt, with the instruction of every matched word appended.
    pub text: String,
    /// The highest level the matched words ask for. The turn runs at it when it is above the
    /// level the session holds, and the session's level returns when the turn ends.
    pub thinking: Option<ThinkingLevel>,
}

/// The effects of `text` for the configured words, or `None` when the keywords are off or no word
/// stands as prose. `text` is the expanded prompt, so a `/template` or skill body counts too.
pub fn effects(text: &str, settings: &MagicKeywordsSettings) -> Option<Effects> {
    if !settings.enabled {
        return None;
    }
    let words: Vec<&str> = settings.words.keys().map(String::as_str).collect();
    let matched = matched_words(text, &words);
    if matched.is_empty() {
        return None;
    }
    let mut prompt = text.to_owned();
    let mut thinking: Option<ThinkingLevel> = None;
    for word in matched {
        let Some(effect) = settings.words.get(word) else {
            continue;
        };
        if let Some(instruction) = effect.instruction.as_deref() {
            let instruction = instruction.trim();
            if !instruction.is_empty() {
                prompt.push_str("\n\n");
                prompt.push_str(instruction);
            }
        }
        if let Some(level) = effect.thinking
            && thinking.is_none_or(|held| level.rank() > held.rank())
        {
            thinking = Some(level);
        }
    }
    Some(Effects {
        text: prompt,
        thinking,
    })
}

/// The byte ranges of `text` that hold one of `words` as standalone prose, in text order.
pub fn ranges(text: &str, words: &[&str]) -> Vec<Range<usize>> {
    if words.is_empty() {
        return Vec::new();
    }
    let masked = mask_non_prose(text);
    let mut found: Vec<Range<usize>> = Vec::new();
    for word in words {
        if word.is_empty() {
            continue;
        }
        found.extend(occurrences(&masked, word));
    }
    found.sort_by_key(|range| range.start);
    found
}

/// Which of `words` stand as prose in `text`, in the order `words` lists them.
fn matched_words<'a>(text: &str, words: &[&'a str]) -> Vec<&'a str> {
    let masked = mask_non_prose(text);
    words
        .iter()
        .copied()
        .filter(|word| !word.is_empty() && !occurrences(&masked, word).is_empty())
        .collect()
}

/// Every standalone occurrence of `word` in the masked text, as byte ranges over the prompt.
fn occurrences(masked: &str, word: &str) -> Vec<Range<usize>> {
    masked
        .match_indices(word)
        .filter(|(at, _)| standalone(masked, *at, word.len()))
        .map(|(at, _)| at..at + word.len())
        .collect()
}

/// Whether the occurrence at `at` is a standalone prose word: sentence punctuation and quotes may
/// touch it, but an identifier, path, file extension, symbol reference or call keeps it in code.
fn standalone(text: &str, at: usize, len: usize) -> bool {
    let before = &text[..at];
    if before.ends_with("::") || before.chars().next_back().is_some_and(binds) {
        return false;
    }
    let after = &text[at + len..];
    let mut chars = after.chars();
    match chars.next() {
        Some(ch) if binds(ch) || ch == '(' => false,
        Some('.') => chars
            .next()
            .is_none_or(|next| !(binds(next) || next == '_')),
        _ => true,
    }
}

/// A character that binds a word into an identifier or a path.
fn binds(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '.' | '/' | '\\' | '-')
}

/// `text` with every fenced code block, inline code span and HTML/XML element blanked to spaces.
/// The length is unchanged, so a match against the mask addresses the original text.
fn mask_non_prose(text: &str) -> Cow<'_, str> {
    if !text.contains('`') && !text.contains('<') && !text.contains("~~~") {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut masked = vec![false; bytes.len()];
    mask_fences(text, &mut masked);
    mask_spans_and_tags(text, &mut masked);
    if !masked.iter().any(|&masked| masked) {
        return Cow::Borrowed(text);
    }
    let mut out = text.as_bytes().to_vec();
    for (byte, masked) in out.iter_mut().zip(&masked) {
        if *masked && *byte != b'\n' {
            *byte = b' ';
        }
    }
    Cow::Owned(String::from_utf8(out).expect("masking keeps the text valid UTF-8"))
}

/// Marks every line of a fenced code block, fences included.
fn mask_fences(text: &str, masked: &mut [bool]) {
    let mut open: Option<(u8, usize)> = None;
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        let end = line_start + line.len();
        let fence = fence_marker(line);
        match (open, fence) {
            (Some((ch, len)), Some((tag, run, rest))) => {
                if tag == ch && run >= len && rest.trim().is_empty() {
                    open = None;
                }
                masked[line_start..end].fill(true);
            }
            (Some(_), None) => masked[line_start..end].fill(true),
            (None, Some((tag, run, rest))) => {
                // A backtick fence's info string may not carry a backtick.
                if !(tag == b'`' && rest.contains('`')) {
                    open = Some((tag, run));
                    masked[line_start..end].fill(true);
                }
            }
            (None, None) => {}
        }
        line_start = end;
    }
}

/// The fence a line opens or closes: up to three spaces, then three or more backticks or tildes,
/// then the rest of the line.
fn fence_marker(line: &str) -> Option<(u8, usize, &str)> {
    let trimmed = line.trim_end_matches(['\n', '\r']);
    let indent = trimmed.len() - trimmed.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &trimmed[indent..];
    let tag = *rest.as_bytes().first()?;
    if tag != b'`' && tag != b'~' {
        return None;
    }
    let run = rest.len() - rest.trim_start_matches(tag as char).len();
    (run >= 3).then(|| (tag, run, &rest[run..]))
}

/// Marks every inline code span and HTML/XML construct that is not already masked.
fn mask_spans_and_tags(text: &str, masked: &mut [bool]) {
    let bytes = text.as_bytes();
    let closes = matching_closes(text, masked);
    let mut i = 0;
    while i < bytes.len() {
        if masked[i] {
            i += 1;
            continue;
        }
        match bytes[i] {
            b'`' => i = mask_code_span(text, i, masked),
            b'<' => i = mask_tag(text, i, masked, &closes),
            _ => i += 1,
        }
    }
}

/// Marks the inline code span opening at `i` and returns the index just past it. A run with no
/// closing run of the same length is literal text, not a span.
fn mask_code_span(text: &str, i: usize, masked: &mut [bool]) -> usize {
    let bytes = text.as_bytes();
    let open = i + bytes[i..].iter().take_while(|&&b| b == b'`').count();
    let run = open - i;
    let mut k = open;
    while k < bytes.len() {
        if masked[k] {
            k += 1;
            continue;
        }
        if bytes[k] == b'`' {
            let close = k + bytes[k..].iter().take_while(|&&b| b == b'`').count();
            if close - k == run {
                masked[i..close].fill(true);
                return close;
            }
            k = close;
            continue;
        }
        k += 1;
    }
    open
}

/// Marks the HTML/XML construct opening at `i` and returns the index just past it: a comment, a
/// tag alone, or an opening tag with the content through its matching close tag. A `<` that opens
/// no tag is prose, and the scan resumes just past it.
fn mask_tag(text: &str, i: usize, masked: &mut [bool], closes: &HashMap<usize, usize>) -> usize {
    let bytes = text.as_bytes();
    if text[i..].starts_with("<!--") {
        let stop = text[i + 4..]
            .find("-->")
            .map_or(bytes.len(), |at| i + 4 + at + 3);
        masked[i..stop].fill(true);
        return stop;
    }
    let mut j = i + 1;
    let closing = bytes.get(j) == Some(&b'/');
    if closing {
        j += 1;
    }
    let Some(name) = tag_name(text, j) else {
        return i + 1;
    };
    let name_end = j + name.len();
    let Some(tag_end) = tag_end(text, name_end) else {
        return i + 1;
    };
    let self_closing = bytes[tag_end - 1] == b'/';
    masked[i..tag_end].fill(true);
    if closing || self_closing {
        return tag_end;
    }
    match closes.get(&i).copied() {
        Some(stop) => {
            masked[i..stop].fill(true);
            stop
        }
        None => tag_end,
    }
}

/// The tag name starting at `at`: a letter, then letters, digits and hyphens.
fn tag_name(text: &str, at: usize) -> Option<&str> {
    let rest = text.get(at..)?;
    let first = rest.chars().next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    let len = rest
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-'))
        .unwrap_or(rest.len());
    Some(&rest[..len])
}

/// The index just past the `>` closing a tag whose attributes begin at `at`, or `None` when the
/// tag is malformed. A quoted attribute may hold a `>`.
fn tag_end(text: &str, at: usize) -> Option<usize> {
    let mut quote = None;
    for (offset, ch) in text[at..].char_indices() {
        match (quote, ch) {
            (Some(open), ch) if ch == open => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(ch),
            (None, '>') => return Some(at + offset + 1),
            (None, '<') => return None,
            (None, _) => {}
        }
    }
    None
}

/// For every opening tag outside a fence, the index just past the `</name>` that balances it,
/// counting nested tags of the same name. An opening tag whose section never closes has no entry.
/// One pass over the text, so a prompt of many unclosed tags costs no more than one of closed ones.
fn matching_closes(text: &str, masked: &[bool]) -> HashMap<usize, usize> {
    let bytes = text.as_bytes();
    let mut closes = HashMap::new();
    let mut open: HashMap<String, Vec<usize>> = HashMap::new();
    for (k, _) in bytes
        .iter()
        .enumerate()
        .filter(|&(k, &b)| b == b'<' && !masked[k])
    {
        let mut m = k + 1;
        let closing = bytes.get(m) == Some(&b'/');
        if closing {
            m += 1;
        }
        let Some(name) = tag_name(text, m) else {
            continue;
        };
        let Some(end) = tag_end(text, m + name.len()) else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        if closing {
            if let Some(opened) = open.get_mut(&name).and_then(Vec::pop) {
                closes.insert(opened, end);
            }
        } else if bytes[end - 1] != b'/' {
            open.entry(name).or_default().push(k);
        }
    }
    closes
}
