//! Head, tail and middle truncation of tool output. Port of the upstream TypeScript
//! `core/tools/truncate.ts` at commit 746d995.
//!
//! Head and tail truncation never return a partial line, except the tail case where one line
//! alone exceeds the byte limit. `truncate_middle` cuts at character boundaries instead.

use crate::format::{split_lines_for_counting, suffix_within_bytes};
use serde::Deserialize;
use std::num::NonZeroUsize;

/// Limits for the built-in tools, from `[tools]`. A tool keeps at most `maxLines` lines and
/// `maxBytes` bytes of its output, and the first limit reached wins. `edit` shows
/// `diffContextLines` unchanged lines around each change in its diff and patch. The `grep`,
/// `find` and `ls` keys are those tools' own limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolLimits {
    pub max_lines: usize,
    pub max_bytes: usize,
    /// Whether a result over `maxBytes` spills its full text to a file whose name the notice carries.
    pub spill_results: bool,
    /// Unchanged lines `edit` shows around each change in its diff and patch.
    pub diff_context_lines: usize,
    /// Longest grep match line kept, in characters. A longer line is cut.
    pub grep_max_line_length: usize,
    /// Matches grep returns when the call sets no `limit`.
    pub grep_limit: usize,
    /// Results find returns when the call sets no `limit`.
    pub find_limit: usize,
    /// Entries ls returns when the call sets no `limit`.
    pub ls_limit: usize,
    /// Factor applied to a truncated result's limit to suggest the `limit` for the next call.
    pub limit_hint_multiplier: usize,
    /// Context lines grep shows around each match when the call sets no `context`.
    pub grep_default_context: usize,
    /// Most context lines grep shows on each side of a match, whatever the call asks for.
    pub grep_max_context: usize,
    /// Most bytes of line buffer a grep grows to for one file. A file with a longer line is
    /// searched with no limit, one such file at a time in the process.
    pub grep_heap_limit_bytes: NonZeroUsize,
}

impl ToolLimits {
    /// The byte cap for a model window: `share_permille` thousandths of the window, in bytes at
    /// `chars_per_token`, never above `max_bytes`. A row with no window, or a share of `0`, keeps
    /// `max_bytes`.
    pub fn byte_cap(
        &self,
        window: Option<u64>,
        share_permille: u64,
        chars_per_token: u64,
    ) -> usize {
        let Some(window) = window.filter(|window| *window > 0) else {
            return self.max_bytes;
        };
        if share_permille == 0 {
            return self.max_bytes;
        }
        let scaled =
            u128::from(window) * u128::from(chars_per_token) * u128::from(share_permille) / 1000;
        let max_bytes = u128::try_from(self.max_bytes).unwrap_or(u128::MAX);
        usize::try_from(scaled.min(max_bytes)).unwrap_or(self.max_bytes)
    }

    /// These limits with the byte cap a model window allows.
    pub fn for_window(
        self,
        window: Option<u64>,
        share_permille: u64,
        chars_per_token: u64,
    ) -> Self {
        Self {
            max_bytes: self.byte_cap(window, share_permille, chars_per_token),
            ..self
        }
    }
}

/// The limit that cut the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncatedBy {
    Lines,
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncationResult {
    /// The kept text.
    pub content: String,
    pub truncated: bool,
    /// The limit that was hit, or `None` when nothing was cut.
    pub truncated_by: Option<TruncatedBy>,
    /// Lines in the original content.
    pub total_lines: usize,
    /// Bytes in the original content.
    pub total_bytes: usize,
    /// Complete lines in `content`.
    pub output_lines: usize,
    /// Bytes in `content`.
    pub output_bytes: usize,
    /// Tail only: the last kept line is a suffix of its original line.
    pub last_line_partial: bool,
    /// Head only: the first line alone exceeds the byte limit, so `content` is empty.
    pub first_line_exceeds_limit: bool,
    pub max_lines: usize,
    pub max_bytes: usize,
}

/// A line cut to a character limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncatedLine {
    pub text: String,
    pub was_truncated: bool,
}

/// Human-readable size, rounded to one decimal place the way JavaScript's `toFixed(1)` rounds
/// (halves go up), so the output matches the upstream output byte for byte.
pub fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    if bytes < 1024 * 1024 {
        return format!("{}KB", fixed_one_decimal(bytes, 1024));
    }
    format!("{}MB", fixed_one_decimal(bytes, 1024 * 1024))
}

/// `value / unit` to one decimal place, halves rounding up. `unit` is even, so the integer
/// division is exact.
fn fixed_one_decimal(value: usize, unit: usize) -> String {
    let tenths = (value * 10 + unit / 2) / unit;
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// The count `split_lines_for_counting` gives, without collecting the lines.
fn count_lines(content: &str) -> usize {
    if content.is_empty() {
        return 0;
    }
    let newlines = content.bytes().filter(|&b| b == b'\n').count();
    newlines + usize::from(!content.ends_with('\n'))
}

fn untouched(
    content: &str,
    max_lines: usize,
    max_bytes: usize,
    total_lines: usize,
) -> TruncationResult {
    TruncationResult {
        content: content.to_owned(),
        truncated: false,
        truncated_by: None,
        total_lines,
        total_bytes: content.len(),
        output_lines: total_lines,
        output_bytes: content.len(),
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Keeps the first lines of `content` that fit `limits`. Suited to file reads, where the
/// beginning matters.
///
/// Never returns partial lines. If the first line exceeds the byte limit, returns empty content
/// with `first_line_exceeds_limit` set.
pub fn truncate_head(content: &str, limits: ToolLimits) -> TruncationResult {
    let ToolLimits {
        max_lines,
        max_bytes,
        ..
    } = limits;
    let total_bytes = content.len();
    let total_lines = count_lines(content);

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return untouched(content, max_lines, max_bytes, total_lines);
    }

    // Past the early return the content is non-empty, so a first line exists.
    let first_line = content.split('\n').next().unwrap_or("");
    if first_line.len() > max_bytes {
        return TruncationResult {
            content: String::new(),
            truncated: true,
            truncated_by: Some(TruncatedBy::Bytes),
            total_lines,
            total_bytes,
            output_lines: 0,
            output_bytes: 0,
            last_line_partial: false,
            first_line_exceeds_limit: true,
            max_lines,
            max_bytes,
        };
    }

    // The kept lines are a prefix of `content`, so their joined text is the prefix of it up to
    // `kept_bytes`: slice it rather than collect the lines and join them again.
    let mut output_lines = 0;
    let mut kept_bytes = 0;
    let mut truncated_by = TruncatedBy::Lines;
    for (index, line) in content.split('\n').take(max_lines.min(total_lines)).enumerate() {
        let line_bytes = line.len() + usize::from(index > 0);
        if kept_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            break;
        }
        output_lines += 1;
        kept_bytes += line_bytes;
    }
    if output_lines >= max_lines && kept_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    let content = content[..kept_bytes].to_owned();
    TruncationResult {
        output_bytes: content.len(),
        content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines,
        last_line_partial: false,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Keeps the last lines of `content` that fit `limits`. Suited to command output, where the end
/// (errors, final results) matters.
///
/// May return a partial last line when a single line alone exceeds the byte limit.
pub fn truncate_tail(content: &str, limits: ToolLimits) -> TruncationResult {
    truncate_tail_to(content, limits.max_lines, limits.max_bytes)
}

/// The tail of `content` cut to explicit line and byte ceilings, for callers that hold plain numbers.
pub fn truncate_tail_to(content: &str, max_lines: usize, max_bytes: usize) -> TruncationResult {
    let total_bytes = content.len();
    let lines = split_lines_for_counting(content);
    let total_lines = lines.len();

    if total_lines <= max_lines && total_bytes <= max_bytes {
        return untouched(content, max_lines, max_bytes, total_lines);
    }

    // Kept lines, last line first.
    let mut kept: Vec<&str> = Vec::new();
    let mut kept_bytes = 0;
    let mut truncated_by = TruncatedBy::Lines;
    let mut last_line_partial = false;
    for &line in lines.iter().rev().take(max_lines) {
        let line_bytes = line.len() + usize::from(!kept.is_empty());
        if kept_bytes + line_bytes > max_bytes {
            truncated_by = TruncatedBy::Bytes;
            // No line fits yet: keep the end of this one.
            if kept.is_empty() {
                let tail = suffix_within_bytes(line, max_bytes);
                kept_bytes = tail.len();
                kept.push(tail);
                last_line_partial = true;
            }
            break;
        }
        kept.push(line);
        kept_bytes += line_bytes;
    }
    if kept.len() >= max_lines && kept_bytes <= max_bytes {
        truncated_by = TruncatedBy::Lines;
    }

    kept.reverse();
    let output_lines = kept.len();
    let content = kept.join("\n");
    TruncationResult {
        output_bytes: content.len(),
        content,
        truncated: true,
        truncated_by: Some(truncated_by),
        total_lines,
        total_bytes,
        output_lines,
        last_line_partial,
        first_line_exceeds_limit: false,
        max_lines,
        max_bytes,
    }
}

/// Cuts `line` to `max_chars` UTF-16 code units, the unit JavaScript's `string.length` counts, and marks
/// the cut with `... [truncated]`. A character that straddles the limit is dropped whole, where
/// JavaScript would keep half of a surrogate pair.
pub fn truncate_line(line: &str, max_chars: usize) -> TruncatedLine {
    let mut units = 0;
    for (index, ch) in line.char_indices() {
        if units + ch.len_utf16() > max_chars {
            return TruncatedLine {
                text: format!("{}... [truncated]", &line[..index]),
                was_truncated: true,
            };
        }
        units += ch.len_utf16();
    }
    TruncatedLine {
        text: line.to_owned(),
        was_truncated: false,
    }
}

/// The text `truncate_middle` returns, and how many characters it cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiddleTruncated {
    /// The kept head, then `…N chars truncated…`, then the kept tail.
    pub text: String,
    /// Characters cut from the middle.
    pub removed_chars: usize,
}

/// Keeps the first `max_bytes / 2` bytes of `text` and the last `max_bytes` minus that, and
/// replaces the middle with `…N chars truncated…`. Each cut moves onto a character boundary, so a
/// character is never split. Returns `None` when `text` already fits in `max_bytes`.
pub fn truncate_middle(text: &str, max_bytes: usize) -> Option<MiddleTruncated> {
    if text.len() <= max_bytes {
        return None;
    }
    let head_bytes = max_bytes / 2;
    let tail_bytes = max_bytes - head_bytes;
    let mut head_end = head_bytes;
    while !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len() - tail_bytes;
    while !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let removed_chars = text[head_end..tail_start].chars().count();
    Some(MiddleTruncated {
        text: format!("{head}…{removed_chars} chars truncated…{tail}"),
        removed_chars,
    })
}
