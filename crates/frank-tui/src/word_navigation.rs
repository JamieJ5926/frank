//! Word cursor movement over plain text.
//!
//! Port of `packages/tui/src/word-navigation.ts` from the TypeScript terminal UI at `746d995`.
//! Boundaries come from ICU word segmentation (`icu_segmenter`), which matches
//! the donor's `Intl.Segmenter` behavior including CJK dictionary breaks and numeric
//! mid-word joiners. Byte offsets replace the donor's UTF-16 offsets. Callers needing
//! the donor's paste-marker tests pass `is_atomic_segment` to treat a slice as one
//! unit.

use icu_segmenter::WordSegmenterBorrowed;
use icu_segmenter::options::{WordBreakInvariantOptions, WordType};

use crate::utils::{PUNCTUATION_CHARS, is_whitespace_char};

fn word_segmenter() -> WordSegmenterBorrowed<'static> {
    icu_segmenter::WordSegmenter::new_auto(WordBreakInvariantOptions::default())
}

fn is_word_like_segment(segment: &str, word_type: WordType) -> bool {
    if segment.is_empty() {
        return false;
    }
    if segment.chars().all(is_whitespace_char) {
        return false;
    }
    word_type != WordType::None
}

#[derive(Clone, Copy)]
pub struct WordSegment<'a> {
    /// Byte offset of the segment in the input.
    pub start: usize,
    /// Segment text.
    pub segment: &'a str,
    /// Whether the donor treats the segment as word-like.
    pub word_like: bool,
}

/// Custom word segmenter: input text in, segments borrowing it out.
pub type WordSegmenterFn<'o> = dyn for<'t> Fn(&'t str) -> Vec<WordSegment<'t>> + 'o;
/// Predicate identifying atomic segments treated as single units.
pub type AtomicSegmentFn<'o> = dyn Fn(&str) -> bool + 'o;

/// Options for word navigation, mirroring the donor's `WordNavigationOptions`.
/// Closures borrow their environment so the editor can capture its live
/// paste-marker set; segments borrow the input text, not the options.
#[derive(Default)]
pub struct WordNavigation<'o> {
    /// Custom segmenter returning word segments for the given text.
    pub segment: Option<&'o WordSegmenterFn<'o>>,
    /// Predicate identifying atomic segments treated as single units.
    pub is_atomic_segment: Option<&'o AtomicSegmentFn<'o>>,
}

/// Default ICU word segments for `text`, mirroring the donor's `wordSegmenter`.
/// The editor merges paste-marker spans into this before passing a custom
/// segmenter back.
#[must_use]
pub fn word_segments(text: &str) -> Vec<WordSegment<'_>> {
    default_segments(text)
}

fn default_segments(text: &str) -> Vec<WordSegment<'_>> {
    let segmenter = word_segmenter();
    let mut out = Vec::new();
    let mut start = 0;
    for (boundary, word_type) in segmenter.segment_str(text).iter_with_word_type() {
        if boundary == 0 {
            continue;
        }
        if boundary > start {
            let segment = &text[start..boundary];
            out.push(WordSegment {
                start,
                segment,
                word_like: is_word_like_segment(segment, word_type),
            });
        }
        start = boundary;
    }
    out
}

fn resolve_segments<'a>(text: &'a str, options: &WordNavigation<'_>) -> Vec<WordSegment<'a>> {
    if let Some(segment) = options.segment {
        segment(text)
    } else {
        default_segments(text)
    }
}

/// Cursor byte offset after moving one word backward from `cursor`.
/// Skips trailing whitespace, then one word-like run (stopping at ASCII
/// punctuation inside it) or one punctuation run. `is_atomic_segment`
/// treats a matching slice as a single unit.
#[must_use]
pub fn find_word_backward(text: &str, cursor: usize, options: &WordNavigation<'_>) -> usize {
    let cursor = cursor.min(text.len());
    if cursor == 0 || !text.is_char_boundary(cursor) {
        return text.len().min(cursor);
    }
    let before = &text[..cursor];
    let segments = resolve_segments(before, options);
    let is_atomic = |s: &str| options.is_atomic_segment.is_some_and(|f| f(s));
    let mut rest: Vec<&WordSegment<'_>> = segments.iter().collect();
    let mut new_cursor = cursor;
    while rest.last().is_some_and(|s| {
        !is_atomic(s.segment) && !s.word_like && s.segment.chars().all(is_whitespace_char)
    }) {
        let s = rest.pop().expect("checked last");
        new_cursor -= s.segment.len();
    }
    let Some(last) = rest.pop() else {
        return new_cursor;
    };
    if is_atomic(last.segment) {
        return new_cursor - last.segment.len();
    }
    if last.word_like {
        let bytes = last.segment.as_bytes();
        let mut last_punct_start: Option<usize> = None;
        for (i, &b) in bytes.iter().enumerate() {
            if PUNCTUATION_CHARS.contains(b as char) {
                last_punct_start = Some(i);
            }
        }
        if let Some(i) = last_punct_start {
            new_cursor - (last.segment.len() - (i + 1))
        } else {
            new_cursor - last.segment.len()
        }
    } else {
        let mut cursor = new_cursor - last.segment.len();
        while let Some(s) = rest.pop() {
            if is_atomic(s.segment) || s.word_like || s.segment.chars().all(is_whitespace_char) {
                break;
            }
            cursor -= s.segment.len();
        }
        cursor
    }
}

/// Cursor byte offset after moving one word forward from `cursor`.
/// Skips leading whitespace, then one word-like run (stopping at the first
/// ASCII punctuation inside it) or one punctuation run. `is_atomic_segment`
/// treats a matching slice as a single unit.
#[must_use]
pub fn find_word_forward(text: &str, cursor: usize, options: &WordNavigation<'_>) -> usize {
    let cursor = cursor.min(text.len());
    if cursor >= text.len() || !text.is_char_boundary(cursor) {
        return text.len();
    }
    let after = &text[cursor..];
    let segments = resolve_segments(after, options);
    let is_atomic = |s: &str| options.is_atomic_segment.is_some_and(|f| f(s));
    let mut new_cursor = cursor;
    let mut index = 0;
    while index < segments.len() {
        let s = &segments[index];
        if !is_atomic(s.segment) && !s.word_like && s.segment.chars().all(is_whitespace_char) {
            new_cursor += s.segment.len();
            index += 1;
        } else {
            break;
        }
    }
    let Some(first) = segments.get(index) else {
        return new_cursor;
    };
    if is_atomic(first.segment) {
        return new_cursor + first.segment.len();
    }
    if first.word_like {
        let idx = first.segment.find(|c: char| PUNCTUATION_CHARS.contains(c));
        new_cursor + idx.unwrap_or(first.segment.len())
    } else {
        let mut cursor = new_cursor;
        for s in segments.iter().skip(index) {
            if is_atomic(s.segment) || s.word_like || s.segment.chars().all(is_whitespace_char) {
                break;
            }
            cursor += s.segment.len();
        }
        cursor
    }
}
