use std::path::Path;

use super::snapshot_tag::{header_matches, is_checked_file, is_installed_copy, snapshot_tag};
use super::{Call, ToolResult};

mod bash_print;

use bash_print::{bash_segment, names_path_in_call};

/// Whether `line` is a numbered item line: digits, then `.`, then a space.
fn is_numbered_item(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut digits = 0;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    digits > 0 && bytes.get(digits) == Some(&b'.') && bytes.get(digits + 1) == Some(&b' ')
}

/// Whether `token` is path-shaped: it contains a `/`, or it contains a `.` and no whitespace.
/// Generic words such as `architect`, `gh` or `main` are not path-shaped, so a step naming one
/// in backticks earns no touch credit from it.
fn is_path_shaped(token: &str) -> bool {
    token.contains('/') || (token.contains('.') && !token.chars().any(|c| c.is_whitespace()))
}

/// The credit tokens one step section names: every path-shaped backticked span (trimmed,
/// placeholders with angle brackets dropped) plus bare path-shaped whitespace tokens, deduped.
/// `section` is fence-stripped by the caller, so a plain backtick span scan suffices here.
fn step_credit(section: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut push = |token: &str| {
        let token = token.trim();
        if !token.is_empty()
            && !token.contains(['<', '>'])
            && is_path_shaped(token)
            && !tokens.iter().any(|t| t == token)
        {
            tokens.push(token.to_owned());
        }
    };
    let mut rest = section;
    while let Some(open) = rest.find('`') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('`') else {
            break;
        };
        push(&after[..close]);
        rest = &after[close + 1..];
    }
    for token in section.split_whitespace() {
        push(token.trim_matches(['`', '*', '_']));
    }
    tokens
}

/// The lines of `body` outside fenced code blocks. A line starting with a triple backtick
/// toggles the fence; the fence lines themselves and everything between them are dropped.
fn outside_fence_lines(body: &str) -> Vec<&str> {
    let mut in_fence = false;
    let mut lines = Vec::new();
    for line in body.lines() {
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            lines.push(line);
        }
    }
    lines
}

/// Each step section's credit tokens, in the order the numbered items outside fenced code
/// blocks appear in `body`. The count may differ from the steps `check` was given (a playbook
/// written with headings instead of numbered items finds none here); the caller aligns by
/// length, never by position alone.
pub(super) fn step_credits(body: &str) -> Vec<Vec<String>> {
    let lines = outside_fence_lines(body);
    let mut starts: Vec<usize> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if is_numbered_item(line) {
            starts.push(index);
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(nth, &start)| {
            let end = starts.get(nth + 1).copied().unwrap_or(lines.len());
            step_credit(&lines[start..end].join("\n"))
        })
        .collect()
}

/// The credit rule: a source line counts as read only when a successful result's own
/// framing proves that line was returned to the lane — inside a segment a call opened
/// for *this* playbook (or a bash print of it), anchored at the source line the
/// producer's window/selector started on, matching the body at that anchor. A line a
/// result merely contains somewhere, a duplicate page, or a literal `…` from another
/// file proves nothing. Truncation credit follows the producer's cut only: a trailing
/// `…` (plus the ANSI reset a coloured prefix earns) whose kept prefix is a proper
/// prefix of the body line at that anchor.
pub(super) fn playbook_read_credited(
    calls: &[Call],
    results: &[ToolResult],
    body: &str,
    playbook: &crate::playbook::PlaybookFile,
) -> bool {
    // `lines()` strips a CRLF terminator whole, on the body and on result text alike,
    // so a CRLF playbook compares line for line with what the producer returned.
    let body_lines: Vec<&str> = body.lines().collect();
    if body_lines.is_empty() {
        return false;
    }
    // The read tool splits the text on `\n`, so a trailing newline leaves an empty last
    // element that a tail selector counts; the tail anchor needs that total.
    let split_total = body.split('\n').count();
    let mut proofs: Vec<(usize, usize)> = Vec::new();
    for result in results.iter().filter(|r| !r.id.is_empty()) {
        if result.name == super::READ_TOOL {
            for segment in read_segments(calls, result, playbook, &body_lines, split_total) {
                if segment.sources.iter().copied().eq(0..body_lines.len())
                    && segment.lines.len() == body_lines.len()
                    && segment.header.is_some_and(|tag| header_matches(tag, &segment.lines))
                {
                    proofs.push((0, body_lines.len()));
                } else if segment.copy_tag.is_some_and(|tag| {
                    !segment.lines.is_empty() && header_matches(tag, &segment.lines)
                }) {
                    proofs.push((0, body_lines.len()));
                } else {
                    proofs.extend(match_at(&segment.lines, &segment.sources, &body_lines));
                }
            }
        } else if result.name == super::BASH_TOOL {
            if let Some(lines) = bash_segment(calls, result, playbook.path()) {
                let sources: Vec<usize> = (0..body_lines.len()).collect();
                proofs.extend(match_at(&lines, &sources, &body_lines));
            }
        }
    }
    proofs.sort_unstable();
    proofs.dedup();
    intervals_cover(&proofs, body_lines.len())
}

/// One returned segment: each shown line with the 0-based source line it was read from.
/// A selection that skips lines lists the selected sources, not a contiguous run.
struct Segment<'a> {
    sources: Vec<usize>,
    lines: Vec<&'a str>,
    /// The content tag of the snapshot header the producer heads a read of the checked file with.
    header: Option<&'a str>,
    /// The content tag of a whole-file read of another installed copy of this playbook.
    copy_tag: Option<&'a str>,
}

/// Credits each shown line that matches the body line at its own source, in order, up
/// to the first mismatch. Each credited line is its own interval, so a line the read
/// did not return is never covered by a neighbour.
fn match_at(lines: &[&str], sources: &[usize], body_lines: &[&str]) -> Vec<(usize, usize)> {
    lines
        .iter()
        .zip(sources)
        .take_while(|&(line, &source)| {
            source < body_lines.len() && line_credited(line, body_lines[source])
        })
        .map(|(_, &source)| (source, source + 1))
        .collect()
}

/// Whether proof intervals `[start, end)` cover `[0, total)`. Backtracking from the
/// first uncovered line: a greedy longest-first pick can strand a later line even
/// when an exact partition exists, so a failed pick is undone and the next tried.
fn intervals_cover(proofs: &[(usize, usize)], total: usize) -> bool {
    fn search(proofs: &[(usize, usize)], used: &mut [bool], covered: usize, total: usize) -> bool {
        if covered >= total {
            return true;
        }
        let mut candidates: Vec<(usize, usize, usize)> = proofs
            .iter()
            .enumerate()
            .filter(|(index, _)| !used[*index])
            .filter_map(|(index, &(start, end))| {
                (start <= covered && end > covered).then_some((end, index, end))
            })
            .collect();
        candidates.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, index, end) in candidates {
            used[index] = true;
            if search(proofs, used, end, total) {
                return true;
            }
            used[index] = false;
        }
        false
    }
    search(proofs, &mut vec![false; proofs.len()], 0, total)
}

/// Whether a segment line credits its body counterpart: equal, or the producer's
/// width cut of it (see `strip_truncation_tail`).
fn line_credited(segment_line: &str, body_line: &str) -> bool {
    segment_line == body_line
        || strip_truncation_tail(segment_line).is_some_and(|prefix| {
            !prefix.is_empty() && prefix.len() < body_line.len() && body_line.starts_with(prefix)
        })
}

/// The kept prefix of a producer width-cut line: a trailing `…` optionally followed
/// by the ANSI reset `truncate_visible` emits when the kept prefix carried an escape
/// (`…\x1b[0m`). A literal ellipsis on a line short enough to fit is returned
/// unchanged by the producer and equal to its body line, so it is credited by
/// equality, never by this cut — and here the segment is anchored to this playbook,
/// so another file's `…` line cannot borrow the credit.
fn strip_truncation_tail(segment_line: &str) -> Option<&str> {
    let no_reset = segment_line
        .strip_suffix("\x1b[0m")
        .or_else(|| segment_line.strip_suffix("\x1b[m"))
        .unwrap_or(segment_line);
    no_reset.strip_suffix('…')
}

/// The segments one successful `read` result proves for this playbook. Empty when the
/// call did not open this playbook, or the result's framing does not pair a segment
/// with it.
fn read_segments<'a>(
    calls: &[Call],
    result: &'a ToolResult,
    playbook: &crate::playbook::PlaybookFile,
    body_lines: &[&str],
    split_total: usize,
) -> Vec<Segment<'a>> {
    let Some((path, offset)) = calls.iter().find_map(|call| match call {
        Call::Read { id, path, offset, .. } if *id == result.id => Some((path.as_str(), *offset)),
        _ => None,
    }) else {
        return Vec::new();
    };
    let text_lines: Vec<&str> = result.text.lines().collect();
    // The heading comes only from a call that names several paths, and the heading's
    // paths appear in that call. A single-path call whose text opens with such a line
    // is the file's own text, so it takes the single-file branch below.
    if let Some(note_paths) = multi_note_paths(text_lines.first().copied()) {
        if note_paths.iter().all(|named| names_path_in_call(path, named)) {
            return multi_segments(
                &text_lines,
                &note_paths,
                offset,
                playbook.path(),
                body_lines,
                split_total,
            );
        }
    }
    let read = without_selector(path);
    if !names_playbook(read, playbook.path()) {
        return Vec::new();
    }
    // A tag proves the checked file's lines, or a whole-file read of an installed copy.
    let tag = text_lines.first().and_then(|line| snapshot_tag(line.trim()));
    let checked = is_checked_file(read, playbook.path());
    let copy = is_installed_copy(read, playbook.copies());
    let (header, copy_tag) = (tag.filter(|_| checked), tag.filter(|_| copy));
    let lines = stripped_lines(&text_lines);
    // A folded summary (`[summary: <lang>, N lines elided]`) proves no source line.
    if lines.first().is_some_and(|l| is_folded_summary(l.trim())) {
        return Vec::new();
    }
    let Some(sources) = window_sources(
        path,
        offset,
        result.details.as_ref(),
        body_lines.len(),
        split_total,
    ) else {
        return Vec::new();
    };
    vec![Segment { sources, lines, header, copy_tag }]
}

/// The shown lines of one entry, owned: no snapshot header, no no-language summary
/// notice, no producer trailers after the shown text. The returned vec owns its
/// references (each still borrows the result text), so a segment built from it
/// outlives the local line vec it was stripped from.
fn stripped_lines<'a>(text_lines: &[&'a str]) -> Vec<&'a str> {
    let mut lines: &[&'a str] = text_lines;
    if let Some((first, rest)) = lines.split_first() {
        let first = first.trim();
        let notice = "[summary: no language configured for this file, showing the whole text]";
        if snapshot_tag(first).is_some() || first == notice {
            lines = rest;
        }
    }
    while lines.last().is_some_and(|l| is_trailer(l)) {
        lines = &lines[..lines.len() - 1];
        if lines.last().is_some_and(|l| l.is_empty()) {
            lines = &lines[..lines.len() - 1];
        }
    }
    lines.to_vec()
}

fn is_folded_summary(line: &str) -> bool {
    line.starts_with("[summary:") && line.contains("lines elided]")
}

fn is_trailer(line: &str) -> bool {
    let line = line.trim();
    let numbered = line.strip_prefix('[').is_some_and(|rest| {
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        digits > 0 && rest[digits..].starts_with(" more lines in ")
    });
    numbered
        || line.starts_with("[Showing lines")
        || (line.starts_with("[Line ") && line.contains(" exceeds "))
        || (line.starts_with("[summary:") && line.contains("lines elided]"))
}

/// The paths a multi-path result's heading names, in print order.
fn multi_note_paths(first: Option<&str>) -> Option<Vec<String>> {
    let rest = first?.trim().strip_prefix("Note: interpreted as ")?;
    let (_, paths) = rest.split_once(" paths: ")?;
    Some(paths.split(", ").map(str::to_owned).collect())
}

/// The segments of a multi-path result that belong to entries naming this playbook.
/// The producer joins entries with a blank line and prints no snapshot header on a
/// raw entry, so entries are chunked on blank lines and paired with the heading's
/// paths in order. An entry that itself contains blank lines spans several chunks;
/// the right span is the one that matches the body at the entry's anchor, and every
/// other entry takes at least one chunk, which bounds the span. A path the producer
/// names in a `[Could not read <path>: ` line failed, so no chunk anywhere is its file.
fn multi_segments<'a>(
    text_lines: &[&'a str],
    note_paths: &[String],
    offset: Option<u64>,
    playbook_path: &Path,
    body_lines: &[&str],
    split_total: usize,
) -> Vec<Segment<'a>> {
    let chunks: Vec<Vec<&'a str>> = text_lines[1..]
        .split(|line| line.is_empty())
        .filter(|chunk| !chunk.is_empty())
        .map(<[&str]>::to_vec)
        .collect();
    let count = note_paths.len();
    let n = chunks.len();
    // Each entry's source window when it names this playbook; `None` proves nothing.
    let windows: Vec<Option<Vec<usize>>> = note_paths
        .iter()
        .map(|named| {
            let failure = format!("[Could not read {named}: ");
            if !names_playbook(without_selector(named), playbook_path)
                || is_conflicts(named)
                || text_lines.iter().any(|line| line.starts_with(&failure))
            {
                return None;
            }
            window_sources(named, offset, None, body_lines.len(), split_total)
        })
        .collect();
    // feasible[i][f]: entries `i..` can take chunks `f..`, one or more chunks each; chunks
    // left after the last entry are allowed. An entry's span therefore starts exactly where
    // the entry before it ends, never inside that entry's chunks.
    let mut feasible = vec![vec![false; n + 1]; count + 1];
    feasible[count].fill(true);
    for i in (0..count).rev() {
        for first in 0..n {
            let ok = (first + 1..=n).any(|last| {
                feasible[i + 1][last]
                    && entry_lines(&chunks, windows[i].as_deref(), first, last, body_lines)
                        .is_some()
            });
            feasible[i][first] = ok;
        }
    }
    let mut out = Vec::new();
    if !feasible[0][0] {
        return out;
    }
    let mut first = 0;
    for i in 0..count {
        // A playbook entry takes the longest span that proves it and leaves a valid rest;
        // an entry that proves nothing takes the shortest span, its own chunk.
        let mut candidates = (first + 1..=n).filter(|&last| feasible[i + 1][last]);
        let window = windows[i].as_deref();
        let found = if window.is_some() {
            candidates.rev().find_map(|last| {
                entry_lines(&chunks, window, first, last, body_lines).map(|l| (last, l))
            })
        } else {
            candidates.find_map(|last| {
                entry_lines(&chunks, window, first, last, body_lines).map(|l| (last, l))
            })
        };
        let Some((last, lines)) = found else {
            break;
        };
        if let Some(sources) = &windows[i] {
            out.push(Segment {
                sources: sources.clone(),
                lines,
                header: None,
                copy_tag: None,
            });
        }
        first = last;
    }
    out
}

/// The lines the entry on chunks `first..last` proves, or `None` when that span cannot be
/// the entry. A chunk after the first that starts a later entry (`[Could not read`, `[Image`)
/// cannot sit inside this span. A span starting at such a chunk is a failed or image entry:
/// it proves nothing, so it must be that one chunk. A playbook entry proves the lines that
/// match its own window, and must match all of them; a folded summary proves nothing.
fn entry_lines<'a>(
    chunks: &[Vec<&'a str>],
    window: Option<&[usize]>,
    first: usize,
    last: usize,
    body_lines: &[&str],
) -> Option<Vec<&'a str>> {
    if is_not_text_entry(chunks[first].first().copied()) {
        return (last == first + 1).then(Vec::new);
    }
    if chunks[first + 1..last]
        .iter()
        .any(|chunk| is_not_text_entry(chunk.first().copied()))
    {
        return None;
    }
    let Some(sources) = window else {
        return Some(Vec::new());
    };
    let mut joined: Vec<&'a str> = Vec::new();
    for chunk in &chunks[first..last] {
        if !joined.is_empty() {
            joined.push("");
        }
        joined.extend_from_slice(chunk);
    }
    let candidate = stripped_lines(&joined);
    if candidate.first().is_some_and(|l| is_folded_summary(l.trim())) {
        return Some(Vec::new());
    }
    let credited = match_at(&candidate, sources, body_lines).len();
    (!candidate.is_empty() && credited == candidate.len()).then_some(candidate)
}

fn is_conflicts(path: &str) -> bool {
    path.rsplit_once(':').is_some_and(|(_, s)| s.eq_ignore_ascii_case("conflicts"))
}

fn is_not_text_entry(first: Option<&str>) -> bool {
    let Some(first) = first else { return true; };
    let first = first.trim();
    first.starts_with("[Could not read ")
        || (first.starts_with("[Image ")
            && first.ends_with("read it in its own call to attach it]"))
}

/// The 0-based source line each line of a read window was read from. Without a selector
/// the producer's `startLine` detail (or the call's `offset`) names the first line and the
/// window runs to the end of the body. With a selector the producer renumbers the selected
/// lines first, so the window indexes the selection: it starts at the selected source line
/// at the window offset and lists each following selected line in turn, skipped lines
/// included. `:conflicts` prints no file lines.
fn window_sources(
    path: &str,
    offset: Option<u64>,
    details: Option<&serde_json::Value>,
    body_len: usize,
    split_total: usize,
) -> Option<Vec<usize>> {
    match selector_anchor(path, body_len, split_total) {
        SelectorAnchor::Conflicts => None,
        SelectorAnchor::Selected(selected) => {
            let at = offset.map_or(0, |n| (n as usize).saturating_sub(1));
            selected
                .get(at..)
                .filter(|rest| !rest.is_empty())
                .map(<[usize]>::to_vec)
        }
        SelectorAnchor::None => {
            let start = match details
                .and_then(|d| d.get("startLine"))
                .and_then(serde_json::Value::as_u64)
                .filter(|n| *n >= 1)
            {
                Some(start_line) => (start_line as usize) - 1,
                None => offset.map_or(0, |n| (n as usize).saturating_sub(1)),
            };
            (start < body_len).then(|| (start..body_len).collect())
        }
    }
}

enum SelectorAnchor {
    None,
    Conflicts,
    Selected(Vec<usize>),
}

/// The source lines (0-based) a path's selector picks from a file of `body_len` lines.
/// `split_total` is the element count of the body split on `\n`, which a tail selector uses.
fn selector_anchor(path: &str, body_len: usize, split_total: usize) -> SelectorAnchor {
    // Take the trailing selector chunks (`:raw:2-5`, `:2-5:raw`, `:conflicts`).
    let mut chunks: Vec<&str> = Vec::new();
    let mut rest = path;
    while let Some((head, tail)) = rest.rsplit_once(':') {
        if looks_like_selector(tail) {
            chunks.push(tail);
            rest = head;
        } else {
            break;
        }
    }
    if chunks.is_empty() {
        return SelectorAnchor::None;
    }
    if chunks.iter().any(|c| c.eq_ignore_ascii_case("conflicts")) {
        return SelectorAnchor::Conflicts;
    }
    let range = chunks.iter().find(|c| !c.eq_ignore_ascii_case("raw"));
    match range {
        None => SelectorAnchor::Selected((0..body_len).collect()),
        Some(range) => match parse_selector_lines(range, body_len, split_total) {
            Some(selected) => SelectorAnchor::Selected(selected),
            None => SelectorAnchor::None,
        },
    }
}

fn parse_selector_lines(range: &str, body_len: usize, split_total: usize) -> Option<Vec<usize>> {
    let range = range.strip_prefix(['L', 'l']).unwrap_or(range);
    if let Some(count) = range.strip_prefix('-') {
        let count: usize = count.parse().ok()?;
        // The read tool's tail starts at element `split_total + 1 - count` (1-based), so
        // a trailing newline's empty element is one of the counted elements.
        let start = (split_total + 1).saturating_sub(count.max(1)).max(1) - 1;
        return Some((start..body_len).collect());
    }
    let elems: Vec<&str> = range.split(',').collect();
    let pin_bare = elems.len() > 1;
    let mut lines: Vec<usize> = Vec::new();
    for elem in &elems {
        let elem = elem.strip_prefix(['L', 'l']).unwrap_or(elem);
        let (start, end) = match elem.find(['-', '+', '.']) {
            None => {
                let n: usize = elem.parse().ok()?;
                if n == 0 {
                    return None;
                }
                (n, if pin_bare { Some(n) } else { None })
            }
            Some(i) => {
                let start: usize = elem[..i].parse().ok()?;
                if start == 0 {
                    return None;
                }
                let tail = if elem.as_bytes()[i] == b'.' {
                    elem[i..].strip_prefix("..")?
                } else {
                    &elem[i + 1..]
                };
                let tail = tail.strip_prefix(['L', 'l']).unwrap_or(tail);
                if elem.as_bytes()[i] == b'+' {
                    let count: usize = tail.parse().ok()?;
                    if count == 0 {
                        return None;
                    }
                    (start, Some(start + count - 1))
                } else if tail.is_empty() {
                    (start, None)
                } else {
                    let end: usize = tail.parse().ok()?;
                    if end < start {
                        return None;
                    }
                    (start, Some(end))
                }
            }
        };
        let lo = start.saturating_sub(1);
        let hi = end.map_or(body_len, |end| end.min(body_len));
        lines.extend(lo..hi);
    }
    lines.sort_unstable();
    lines.dedup();
    Some(lines)
}

fn looks_like_selector(chunk: &str) -> bool {
    chunk.eq_ignore_ascii_case("raw")
        || chunk.eq_ignore_ascii_case("conflicts")
        || (!chunk.is_empty()
            && chunk.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | 'L' | 'l'))
            && chunk
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, ',' | '-' | '+' | '.' | 'L' | 'l')))
}

fn without_selector(path: &str) -> &str {
    let mut rest = path;
    while let Some((head, tail)) = rest.rsplit_once(':') {
        if !looks_like_selector(tail) {
            break;
        }
        rest = head;
    }
    rest
}

/// Whether a read path names this playbook: its exact path, or a path ending in
/// `playbooks/<file name>` — the test the old `reads_playbook` used for a `read`.
fn names_playbook(path: &str, playbook_path: &Path) -> bool {
    let read = Path::new(path);
    read == playbook_path
        || playbook_path
            .file_name()
            .is_some_and(|file| read.ends_with(Path::new("playbooks").join(file)))
}
