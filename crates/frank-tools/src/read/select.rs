//! Which lines of a text a selector, an offset and a limit pick.
//!
//! Source: crates/frank-tools/src/read.rs (`sed_line`, `select_lines`, `raw_window`).

use std::borrow::Cow;
use std::ops::Range;

use anyhow::{Result, bail};
use frank_fs::path_utils::{LineSpan, Selector};

use super::to_usize;

/// File line a `sed -n` recovery should print. One span maps back to the file. A comma list
/// does not, so that notice keeps the selected line and still names a path `sed` can open.
pub(super) fn sed_line(selector: Option<&Selector>, start_line: usize, file_lines: usize) -> usize {
    let Some(selector) = selector else {
        return start_line + 1;
    };
    let [span] = selector.spans.as_slice() else {
        return start_line + 1;
    };
    match *span {
        LineSpan::Range { start, .. } => to_usize(u64::from(start)) + start_line,
        LineSpan::Tail { lines } => file_lines
            .saturating_sub(to_usize(u64::from(lines)))
            .saturating_add(1)
            .saturating_add(start_line),
    }
}

/// The lines a selector picks, spans in order, joined with `\n`, and the 1-indexed source line
/// of each picked line. No spans means the whole text, borrowed.
pub(super) fn select_lines<'a>(
    source: &'a str,
    selector: Option<&Selector>,
) -> Result<(Cow<'a, str>, Vec<usize>)> {
    let spans: &[LineSpan] = match selector {
        Some(selector) => &selector.spans,
        None => &[],
    };
    if spans.is_empty() {
        let total = source.split('\n').count();
        return Ok((Cow::Borrowed(source), (1..=total).collect()));
    }
    let lines: Vec<&str> = source.split('\n').collect();
    let total = lines.len();
    let mut picked: Vec<&str> = Vec::new();
    let mut numbers: Vec<usize> = Vec::new();
    for span in spans {
        let (start, end) = match *span {
            LineSpan::Range { start, end } => {
                let start = to_usize(u64::from(start));
                if start > total {
                    bail!("Offset {start} is beyond end of file ({total} lines total)");
                }
                let end = end.map_or(total, |end| to_usize(u64::from(end))).min(total);
                (start, end)
            }
            LineSpan::Tail { lines: count } => {
                let count = to_usize(u64::from(count));
                ((total + 1).saturating_sub(count).max(1), total)
            }
        };
        picked.extend_from_slice(&lines[start - 1..end]);
        numbers.extend(start..=end);
    }
    Ok((Cow::Owned(picked.join("\n")), numbers))
}

/// The raw selection cut by offset and limit, verbatim. No truncation and no notice. Also the
/// range of selected lines it kept, so the caller can map them back to source lines.
pub(super) fn raw_window(
    selected: &str,
    offset: Option<u64>,
    limit: Option<u64>,
) -> Result<(String, Range<usize>)> {
    let lines: Vec<&str> = selected.split('\n').collect();
    let start = offset.map_or(0, |offset| to_usize(offset.saturating_sub(1)));
    if start >= lines.len() {
        bail!(
            "Offset {} is beyond end of file ({} lines total)",
            offset.unwrap_or_default(),
            lines.len()
        );
    }
    let end = limit.map_or(lines.len(), |limit| {
        start.saturating_add(to_usize(limit)).min(lines.len())
    });
    Ok((lines[start..end].join("\n"), start..end))
}
