//! Matching, replacement, and diff helpers for the edit tool. Port of pi's
//! `core/tools/edit-diff.ts` at a pinned commit.
//!
//! Offsets are byte offsets into one string. Pi uses UTF-16 offsets, but every offset here comes
//! from the same string it indexes, so the result is the same. Cut: pi's `computeEditsDiff` and
//! `computeEditDiff` (the TUI preview), which have no caller in M1.
//!
//! Diffs are a port of jsdiff 8.0.4 (`line_diff` for `diffLines`, `unified_patch` for
//! `structuredPatch`), so the output matches pi byte for byte, including which repeated lines pair up.
//!
//! Not a port: the text a not-found error adds after pi's sentence, which shows the closest lines
//! of the file. A near match is only shown, never applied.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

use anyhow::{Result, anyhow, bail};
use frank_machine::host::truncate_visible;
use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

#[path = "edit/line_diff.rs"]
mod line_diff;
#[path = "edit/unified_patch.rs"]
mod unified_patch;

/// One replacement the model asked for. Field names match the tool's JSON Schema.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
}

/// How much of the file a not-found error may show. `max_lines` 0 shows no file lines;
/// `max_line_width` 0 cuts no line, as in `read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HintLimits {
    pub max_lines: usize,
    pub max_bytes: usize,
    pub max_line_width: usize,
}

/// The lowest score at which lines are shown. Below it they share so little with `oldText` that
/// showing them would point the model at the wrong place.
const HINT_MIN_SIMILARITY: f64 = 0.6;

/// The largest file a not-found error searches, so a failed edit stays cheap. The work is linear:
/// scoring makes at most two passes over the file's characters and one over `oldText`, with one
/// map lookup per character. Past this or the `oldText` bound the error is the plain sentence.
const HINT_MAX_FILE_BYTES: usize = 512 * 1024;

/// The largest `oldText` a not-found error searches for, which bounds the trigram map built from it.
const HINT_MAX_OLD_TEXT_BYTES: usize = 64 * 1024;

/// Lines shown on each side of the closest window, so an `oldText` that starts or ends one line
/// off can be corrected without another read.
const HINT_CONTEXT_LINES: usize = 1;

pub fn normalize_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Splits `raw` into `(body, ending)` lines. The ending is `\r\n`, `\n`, `\r`, or empty when the
/// final line has no newline.
fn split_line_endings(raw: &str) -> Vec<(&str, &str)> {
    let mut lines = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        let Some(at) = rest.find(['\r', '\n']) else {
            lines.push((rest, ""));
            break;
        };
        let ending_len = if rest[at..].starts_with("\r\n") { 2 } else { 1 };
        lines.push((&rest[..at], &rest[at..at + ending_len]));
        rest = &rest[at + ending_len..];
    }
    lines
}

/// The nearest non-empty ending to line `at`: the previous line first, then the next one.
fn nearest_ending<'a>(lines: &[(&str, &'a str)], at: usize) -> &'a str {
    lines[..at]
        .iter()
        .rev()
        .chain(lines[at..].iter())
        .map(|&(_, ending)| ending)
        .find(|ending| !ending.is_empty())
        .unwrap_or("\n")
}

/// Writes `edited_lf` (LF text) in the line endings `raw` had. A line the edit did not change keeps
/// its own ending. A changed line keeps the ending of the removed line at the same index, else the
/// first ending the removed run had, else the nearest original ending. An inserted line takes the
/// nearest original ending.
/// An added line with no newline is written with none. If the diff and `raw` disagree, the rest of
/// `edited_lf` is written as LF.
pub fn restore_untouched_line_endings(raw: &str, edited_lf: &str) -> String {
    let raw_lines = split_line_endings(raw);
    if raw_lines.is_empty() {
        return edited_lf.to_owned();
    }
    let raw_lf = normalize_to_lf(raw);
    let parts = line_diff::diff_lines(&raw_lf, edited_lf);
    let mut parts = parts.iter().peekable();
    let mut out = String::with_capacity(raw.len() + edited_lf.len());
    let mut raw_at = 0;
    let mut edited_at = 0;
    'walk: while let Some(part) = parts.next() {
        if !part.added && !part.removed {
            for line in &part.lines {
                let Some(&(body, ending)) = raw_lines.get(raw_at) else {
                    break 'walk;
                };
                if line.strip_suffix('\n').unwrap_or(line) != body {
                    break 'walk;
                }
                out.push_str(body);
                out.push_str(ending);
                raw_at += 1;
                edited_at += line.len();
            }
            continue;
        }
        let (removed_endings, added) = if part.removed {
            let count = part.lines.len();
            let Some(removed) = raw_lines.get(raw_at..raw_at + count) else {
                break 'walk;
            };
            let endings: Vec<&str> = removed.iter().map(|&(_, ending)| ending).collect();
            raw_at += count;
            (endings, parts.next_if(|next| next.added))
        } else {
            (Vec::new(), Some(part))
        };
        let Some(added) = added else {
            continue;
        };
        let first_removed_ending = removed_endings.iter().copied().find(|e| !e.is_empty());
        for (index, line) in added.lines.iter().enumerate() {
            let ending = match line.strip_suffix('\n') {
                None => "",
                Some(_) if removed_endings.is_empty() => nearest_ending(&raw_lines, raw_at),
                Some(_) => removed_endings
                    .get(index)
                    .copied()
                    .filter(|e| !e.is_empty())
                    .or(first_removed_ending)
                    .filter(|e| !e.is_empty())
                    .unwrap_or_else(|| nearest_ending(&raw_lines, raw_at)),
            };
            match line.strip_suffix('\n') {
                Some(body) => {
                    out.push_str(body);
                    out.push_str(ending);
                }
                None => out.push_str(line),
            }
            edited_at += line.len();
        }
    }
    out.push_str(&edited_lf[edited_at..]);
    out
}

/// JavaScript's `trimEnd` set: Rust's White_Space minus U+0085, plus U+FEFF.
fn is_js_trailing_whitespace(ch: char) -> bool {
    ch == '\u{FEFF}' || (ch.is_whitespace() && ch != '\u{0085}')
}

/// Folds smart quotes, dashes and special spaces to their ASCII forms.
fn fold_for_loose_match(ch: char) -> char {
    match ch {
        '\u{2018}'..='\u{201B}' => '\'',
        '\u{201C}'..='\u{201F}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

/// Whether `segment`, whose last char is `previous`, can be normalized without `next`: `next`
/// starts with a starter and does not compose with the segment. A newline is always alone.
fn is_segment_boundary(segment: &str, previous: char, next: char) -> bool {
    if previous == '\n' || next == '\n' || (previous.is_ascii() && next.is_ascii()) {
        return true;
    }
    std::iter::once(next)
        .nfkd()
        .next()
        .is_some_and(|first| canonical_combining_class(first) == 0)
        && segment
            .nfkc()
            .chain(std::iter::once(next).nfkc())
            .eq(segment.chars().chain(std::iter::once(next)).nfkc())
}

/// Text normalized for loose matching (pi's `normalizeForFuzzyMatch`: NFKC, trailing whitespace
/// stripped per line, quotes, dashes and spaces folded), with the offsets where it lines up with
/// its source.
struct Normalized {
    text: String,
    /// `(offset in text, offset in the source)` at every segment edge, in source order. Trimmed
    /// whitespace leaves several source offsets on one text offset.
    boundaries: Vec<(usize, usize)>,
}

impl Normalized {
    fn new(source: &str) -> Self {
        let mut out = Self {
            text: String::with_capacity(source.len()),
            boundaries: Vec::with_capacity(source.len() + 1),
        };
        let mut line_start = 0;
        let mut segment_start = 0;
        let mut previous = None;
        for (at, ch) in source.char_indices() {
            if previous.is_some_and(|previous| {
                is_segment_boundary(&source[segment_start..at], previous, ch)
            }) {
                out.push_segment(&source[segment_start..at], segment_start, &mut line_start);
                segment_start = at;
            }
            previous = Some(ch);
        }
        if segment_start < source.len() {
            out.push_segment(&source[segment_start..], segment_start, &mut line_start);
        }
        out.trim_line(line_start);
        out.boundaries.push((out.text.len(), source.len()));
        out
    }

    /// Appends the segment at `source_start`. `line_start` is where the current line begins in
    /// `text`.
    fn push_segment(&mut self, segment: &str, source_start: usize, line_start: &mut usize) {
        if segment == "\n" {
            self.trim_line(*line_start);
            self.boundaries.push((self.text.len(), source_start));
            self.text.push('\n');
            *line_start = self.text.len();
            return;
        }
        self.boundaries.push((self.text.len(), source_start));
        if segment.len() == 1 {
            // One byte is one ASCII char, which NFKC and folding leave as it is.
            self.text.push_str(segment);
        } else {
            self.text.extend(segment.nfkc().map(fold_for_loose_match));
        }
    }

    fn trim_line(&mut self, line_start: usize) {
        let len = line_start
            + self.text[line_start..]
                .trim_end_matches(is_js_trailing_whitespace)
                .len();
        self.text.truncate(len);
        for boundary in self.boundaries.iter_mut().rev() {
            if boundary.0 <= len {
                break;
            }
            boundary.0 = len;
        }
    }

    /// The source range behind the non-empty `range` of `text`, or `None` when an end falls
    /// inside an expanded or composed character. The range takes the trailing whitespace of a
    /// line it reaches the end of, but not of a line before its start or after a final newline.
    fn source_range(&self, range: Range<usize>) -> Option<Range<usize>> {
        let after_start = self
            .boundaries
            .partition_point(|&(offset, _)| offset <= range.start);
        let &(start_offset, start) = self.boundaries.get(after_start.checked_sub(1)?)?;
        let end_at = if self.text[range.clone()].ends_with('\n') {
            self.boundaries
                .partition_point(|&(offset, _)| offset < range.end)
        } else {
            self.boundaries
                .partition_point(|&(offset, _)| offset <= range.end)
                .checked_sub(1)?
        };
        let &(end_offset, end) = self.boundaries.get(end_at)?;
        (start_offset == range.start && end_offset == range.end).then_some(start..end)
    }
}

/// One line as loose matching compares it.
pub(crate) fn loose_line(line: &str) -> String {
    Normalized::new(line).text
}

/// The range of `content` that edit `index` replaces: its exact match, else its match in
/// normalized space, or `None` when it has neither. `normalized` holds the normalized `content`
/// once some edit has needed it.
fn locate(
    content: &str,
    old_text: &str,
    normalized: &mut Option<Normalized>,
    path: &str,
    index: usize,
    total: usize,
) -> Result<Option<Range<usize>>> {
    if let Some(start) = content.find(old_text) {
        let occurrences = content.matches(old_text).count();
        if occurrences > 1 {
            return Err(duplicate_error(path, index, total, occurrences));
        }
        return Ok(Some(start..start + old_text.len()));
    }
    let old = Normalized::new(old_text).text;
    if old.is_empty() {
        return Ok(None);
    }
    let normalized = normalized.get_or_insert_with(|| Normalized::new(content));
    let Some(start) = normalized.text.find(&old) else {
        return Ok(None);
    };
    let occurrences = normalized.text.matches(&old).count();
    if occurrences > 1 {
        return Err(duplicate_error(path, index, total, occurrences));
    }
    // Normalizing trims oldText's trailing whitespace; the range takes it when the content has it.
    let kept = old_text.trim_end_matches(|c| c != '\n' && is_js_trailing_whitespace(c));
    let tail: String = old_text[kept.len()..]
        .nfkc()
        .map(fold_for_loose_match)
        .collect();
    let mut end = start + old.len();
    if normalized.text[end..].starts_with(&tail) {
        end += tail.len();
    }
    Ok(normalized.source_range(start..end))
}

/// One located replacement, as a byte range of the original content.
struct Replacement {
    edit_index: usize,
    range: Range<usize>,
    new_text: String,
}

/// Replaces each range with its `new_text`. `replacements` is sorted by start and does not
/// overlap.
fn apply_replacements(content: &str, replacements: &[Replacement]) -> String {
    let mut out = String::with_capacity(content.len());
    let mut cursor = 0;
    for replacement in replacements {
        out.push_str(&content[cursor..replacement.range.start]);
        out.push_str(&replacement.new_text);
        cursor = replacement.range.end;
    }
    out.push_str(&content[cursor..]);
    out
}

fn empty_old_text_error(path: &str, index: usize, total: usize) -> anyhow::Error {
    if total == 1 {
        anyhow!("oldText must not be empty in {path}.")
    } else {
        anyhow!("edits[{index}].oldText must not be empty in {path}.")
    }
}

/// `hint` is empty or starts with a newline; see [`not_found_hint`].
fn not_found_error(path: &str, index: usize, total: usize, hint: &str) -> anyhow::Error {
    if total == 1 {
        anyhow!(
            "Could not find the exact text in {path}. The old text must match exactly including all whitespace and newlines.{hint}"
        )
    } else {
        anyhow!(
            "Could not find edits[{index}] in {path}. The oldText must match exactly including all whitespace and newlines.{hint}"
        )
    }
}

/// What follows the not-found sentence: whether `newText` is already in the file, and the lines
/// closest to `oldText`. `normalized` is the file's own text, so shown lines are its own bytes.
fn not_found_hint(normalized: &str, edit: &Edit, limits: HintLimits) -> String {
    let mut hint = String::new();
    if normalized.len() > HINT_MAX_FILE_BYTES || edit.old_text.len() > HINT_MAX_OLD_TEXT_BYTES {
        return hint;
    }
    // An `oldText` that holds `newText` is a deletion or a trim, where finding `newText` says
    // nothing about whether the edit ran.
    if !edit.new_text.trim().is_empty()
        && !edit.old_text.contains(&edit.new_text)
        && let Some(at) = normalized.find(&edit.new_text)
    {
        let line = normalized[..at].matches('\n').count() + 1;
        hint.push_str(&format!(
            "\nThe newText is already in the file at line {line}; this edit may already be applied."
        ));
    }
    if let Some(lines) = closest_lines(normalized, &edit.old_text, limits) {
        hint.push('\n');
        hint.push_str(&lines);
    }
    hint
}

/// Every run of three characters in the trimmed line with a newline on each side, so the start
/// and end of a line count too. A blank line has none.
fn line_trigrams(line: &str) -> impl Iterator<Item = [char; 3]> + '_ {
    let mut chars = std::iter::once('\n')
        .chain(line.trim().chars())
        .chain(std::iter::once('\n'));
    let first = chars.next();
    let second = chars.next();
    let mut pair = first.zip(second);
    chars.filter_map(move |third| {
        let (first, second) = pair?;
        pair = Some((second, third));
        Some([first, second, third])
    })
}

/// The Dice coefficient of the trigrams of `oldText` and of a window of file lines, kept up to
/// date as lines enter and leave so no window is counted twice.
struct Similarity {
    /// Each trigram of `oldText`, as (times in `oldText`, times in the window).
    counts: HashMap<[char; 3], (usize, usize)>,
    old_total: usize,
    window_total: usize,
    overlap: usize,
}

impl Similarity {
    fn new(old_lines: &[&str]) -> Self {
        let mut counts: HashMap<[char; 3], (usize, usize)> = HashMap::new();
        let mut old_total = 0;
        for trigram in old_lines.iter().flat_map(|line| line_trigrams(line)) {
            counts.entry(trigram).or_default().0 += 1;
            old_total += 1;
        }
        Self {
            counts,
            old_total,
            window_total: 0,
            overlap: 0,
        }
    }

    fn add(&mut self, line: &str) {
        for trigram in line_trigrams(line) {
            self.window_total += 1;
            if let Some((want, have)) = self.counts.get_mut(&trigram) {
                if *have < *want {
                    self.overlap += 1;
                }
                *have += 1;
            }
        }
    }

    /// `line` must be in the window.
    fn remove(&mut self, line: &str) {
        for trigram in line_trigrams(line) {
            self.window_total -= 1;
            if let Some((want, have)) = self.counts.get_mut(&trigram) {
                *have -= 1;
                if *have < *want {
                    self.overlap -= 1;
                }
            }
        }
    }

    fn score(&self) -> f64 {
        2.0 * self.overlap as f64 / (self.old_total + self.window_total) as f64
    }
}

/// The heading and lines of the file's window most like `old_text`, or `None` when none is like
/// enough or `limits` leaves no room for a line.
///
/// The lines carry no line numbers: the secret masker replaces exact text in the finished tool
/// result, and a prefix inside a multi-line secret would stop it matching.
fn closest_lines(normalized: &str, old_text: &str, limits: HintLimits) -> Option<String> {
    if limits.max_lines == 0 {
        return None;
    }
    let old_lines: Vec<&str> = old_text.split('\n').collect();
    let is_text = |line: &&str| !line.trim().is_empty();
    let from = old_lines.iter().position(is_text)?;
    let to = old_lines.iter().rposition(is_text)?;
    let old_lines = &old_lines[from..=to];

    // A final newline ends the last line; it does not start an empty one.
    let body = normalized.strip_suffix('\n').unwrap_or(normalized);
    let mut similarity = Similarity::new(old_lines);
    let mut entering = body.split('\n');
    let mut width = 0_usize;
    for line in entering.by_ref().take(old_lines.len()) {
        similarity.add(line);
        width += 1;
    }
    let mut leaving = body.split('\n');
    let mut total = width;
    let (mut best_score, mut best) = (similarity.score(), 0_usize);
    for (line, gone) in entering.zip(&mut leaving) {
        similarity.add(line);
        similarity.remove(gone);
        total += 1;
        let score = similarity.score();
        if score > best_score {
            (best_score, best) = (score, total - width);
        }
    }
    if best_score < HINT_MIN_SIMILARITY {
        return None;
    }

    let mut start = best.saturating_sub(HINT_CONTEXT_LINES);
    let end = (best + width + HINT_CONTEXT_LINES).min(total);
    // Too long to show whole: begin near where the texts part, which is what the model must fix.
    if end - start > limits.max_lines
        && let Some(differs) = body
            .split('\n')
            .skip(best)
            .zip(old_lines)
            .position(|(line, old)| line != *old)
    {
        // The line before the difference is context; with room for one line, show the difference.
        start = (best + differs)
            .saturating_sub(usize::from(limits.max_lines > 1))
            .min(end - limits.max_lines)
            .max(start);
    }

    let mut shown = String::new();
    let mut count = 0;
    for line in body
        .split('\n')
        .skip(start)
        .take((end - start).min(limits.max_lines))
    {
        let line = if limits.max_line_width == 0 {
            Cow::Borrowed(line)
        } else {
            truncate_visible(line, limits.max_line_width)
        };
        let newline = usize::from(count > 0);
        if shown.len() + newline + line.len() > limits.max_bytes {
            break;
        }
        if count > 0 {
            shown.push('\n');
        }
        shown.push_str(&line);
        count += 1;
    }
    let first = start + 1;
    match count {
        0 => None,
        1 => Some(format!("Closest line in the file, {first}:\n{shown}")),
        _ => Some(format!(
            "Closest lines in the file, {first}-{}:\n{shown}",
            start + count
        )),
    }
}

fn duplicate_error(path: &str, index: usize, total: usize, occurrences: usize) -> anyhow::Error {
    if total == 1 {
        anyhow!(
            "Found {occurrences} occurrences of the text in {path}. The text must be unique. Please provide more context to make it unique."
        )
    } else {
        anyhow!(
            "Found {occurrences} occurrences of edits[{index}] in {path}. Each oldText must be unique. Please provide more context to make it unique."
        )
    }
}

fn no_change_error(path: &str, total: usize) -> anyhow::Error {
    if total == 1 {
        anyhow!(
            "No changes made to {path}. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
        )
    } else {
        anyhow!("No changes made to {path}. The replacements produced identical content.")
    }
}

/// pi's `applyEditsToNormalizedContent`: applies `edits` to LF-normalized `normalized` and returns
/// the new content. Every edit is located on its own against the same original, and the
/// replacements must not overlap. No byte outside a matched range changes, whether the match was
/// exact or only after normalization.
///
/// `hint` is asked only when an `oldText` is not found. `None` means the model may not read this
/// file, so the error says nothing about what is in it.
pub fn apply_edits_to_normalized_content(
    normalized: &str,
    edits: &[Edit],
    path: &str,
    hint: impl FnOnce() -> Option<HintLimits>,
) -> Result<String> {
    let edits: Vec<Edit> = edits
        .iter()
        .map(|edit| Edit {
            old_text: normalize_to_lf(&edit.old_text),
            new_text: normalize_to_lf(&edit.new_text),
        })
        .collect();
    let total = edits.len();

    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(empty_old_text_error(path, index, total));
        }
    }

    let mut loose = None;
    let mut matched = Vec::with_capacity(total);
    for (edit_index, edit) in edits.into_iter().enumerate() {
        let Some(range) = locate(
            normalized,
            &edit.old_text,
            &mut loose,
            path,
            edit_index,
            total,
        )?
        else {
            let hint = hint()
                .map(|limits| not_found_hint(normalized, &edit, limits))
                .unwrap_or_default();
            return Err(not_found_error(path, edit_index, total, &hint));
        };
        matched.push(Replacement {
            edit_index,
            range,
            new_text: edit.new_text,
        });
    }

    matched.sort_by_key(|replacement| replacement.range.start);
    for pair in matched.windows(2) {
        let (previous, current) = (&pair[0], &pair[1]);
        if previous.range.end > current.range.start {
            bail!(
                "edits[{}] and edits[{}] overlap in {path}. Merge them into one edit or target disjoint regions.",
                previous.edit_index,
                current.edit_index
            );
        }
    }

    let new_content = apply_replacements(normalized, &matched);
    if new_content == normalized {
        return Err(no_change_error(path, total));
    }
    Ok(new_content)
}

/// pi's `generateUnifiedPatch`: a standard unified patch with file headers and `context_lines`
/// unchanged lines around each change.
pub fn generate_unified_patch(
    path: &str,
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> String {
    unified_patch::unified_patch(
        path,
        &line_diff::diff_lines(old_content, new_content),
        context_lines,
    )
}

/// The display diff and the first changed line in the new file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayDiff {
    pub diff: String,
    pub first_changed_line: Option<usize>,
}

/// Builds pi's display diff: `+N text`, `-N text`, and ` N text` lines, a `...` line where
/// unchanged lines are skipped, and line numbers padded to the width of the largest line number.
struct DiffWriter {
    width: usize,
    old_line: usize,
    new_line: usize,
    lines: Vec<String>,
}

impl DiffWriter {
    fn change(&mut self, inserted: bool, text: &str) {
        if inserted {
            self.lines
                .push(format!("+{:>w$} {text}", self.new_line, w = self.width));
            self.new_line += 1;
        } else {
            self.lines
                .push(format!("-{:>w$} {text}", self.old_line, w = self.width));
            self.old_line += 1;
        }
    }

    fn context(&mut self, text: &str) {
        self.lines
            .push(format!(" {:>w$} {text}", self.old_line, w = self.width));
        self.old_line += 1;
        self.new_line += 1;
    }

    fn skip(&mut self, count: usize) {
        self.lines.push(format!(" {:>w$} ...", "", w = self.width));
        self.old_line += count;
        self.new_line += count;
    }

    fn pass_over(&mut self, count: usize) {
        self.old_line += count;
        self.new_line += count;
    }
}

fn strip_newline(line: &str) -> &str {
    line.strip_suffix('\n').unwrap_or(line)
}

/// pi's `generateDiffString`.
pub fn generate_diff_string(
    old_content: &str,
    new_content: &str,
    context_lines: usize,
) -> DisplayDiff {
    let parts = line_diff::diff_lines(old_content, new_content);

    let width = old_content
        .split('\n')
        .count()
        .max(new_content.split('\n').count())
        .to_string()
        .len();
    let mut writer = DiffWriter {
        width,
        old_line: 1,
        new_line: 1,
        lines: Vec::new(),
    };
    let mut first_changed_line = None;
    let mut last_was_change = false;

    for (index, part) in parts.iter().enumerate() {
        // Unchanged runs are walked in place: a sparse edit of a large file shows a few lines of
        // each one, so none of them is copied into a Vec of its own.
        let lines = &part.lines;

        if part.added || part.removed {
            first_changed_line.get_or_insert(writer.new_line);
            for &line in lines {
                writer.change(part.added, strip_newline(line));
            }
            last_was_change = true;
            continue;
        }

        let has_leading_change = last_was_change;
        let has_trailing_change = parts
            .get(index + 1)
            .is_some_and(|next| next.added || next.removed);
        match (has_leading_change, has_trailing_change) {
            (true, true) if lines.len() <= context_lines * 2 => {
                for &line in lines {
                    writer.context(strip_newline(line));
                }
            }
            (true, true) => {
                let leading = &lines[..context_lines];
                let trailing = &lines[lines.len() - context_lines..];
                let skipped = lines.len() - leading.len() - trailing.len();
                for &line in leading {
                    writer.context(strip_newline(line));
                }
                writer.skip(skipped);
                for &line in trailing {
                    writer.context(strip_newline(line));
                }
            }
            (true, false) => {
                let shown = &lines[..lines.len().min(context_lines)];
                let skipped = lines.len() - shown.len();
                for &line in shown {
                    writer.context(strip_newline(line));
                }
                if skipped > 0 {
                    writer.skip(skipped);
                }
            }
            (false, true) => {
                let skipped = lines.len().saturating_sub(context_lines);
                if skipped > 0 {
                    writer.skip(skipped);
                }
                for &line in &lines[skipped..] {
                    writer.context(strip_newline(line));
                }
            }
            (false, false) => writer.pass_over(lines.len()),
        }
        last_was_change = false;
    }

    DisplayDiff {
        diff: writer.lines.join("\n"),
        first_changed_line,
    }
}
