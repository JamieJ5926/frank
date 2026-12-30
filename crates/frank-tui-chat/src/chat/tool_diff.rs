//! Display-diff rows for the tool card: each row's sign column, colour and context flag.

use super::look::Look;
use super::tool_card::BodyRow;
use std::borrow::Cow;

/// Stands before the line's own text in a row that carries no line number: a streamed preview row,
/// whose producer (`frank-tools-lanes`, `tools/stream_preview.rs`) holds the same char, or a row
/// `mark_raw_rows` marked.
const LINE_START: char = '\u{1f}';

/// The sign part and the line's own text of a row that carries `LINE_START`. Only the prefixes
/// the producers write count, so the char inside a line's own text stays there.
pub(super) fn marked_row(row: &str) -> Option<(&str, &str)> {
    row.split_once(LINE_START)
        .filter(|(sign, _)| matches!(*sign, "+" | "-" | " " | "+ " | "- "))
}

/// A row without its `LINE_START`, and the line's own text when it carried one.
fn source_row(row: &str) -> (Cow<'_, str>, Option<&str>) {
    match marked_row(row) {
        Some((sign, line)) => (Cow::Owned(format!("{sign}{line}")), Some(line)),
        None => (Cow::Borrowed(row), None),
    }
}

/// Raw `git diff` hunk rows for `diff_rows`. They never carry a line number, so `LINE_START` goes
/// after each sign. A row with no sign, such as an empty one or `\ No newline at end of file`, is
/// left as it is.
pub(super) fn mark_raw_rows(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for row in text.split_inclusive('\n') {
        if row.starts_with(['+', '-', ' ']) {
            out.push_str(&row[..1]);
            out.push(LINE_START);
            out.push_str(&row[1..]);
        } else {
            out.push_str(row);
        }
    }
    out
}

/// A display-diff row with its sign in a column of its own: the row `+2 bravo` draws as `+ 2 bravo`,
/// so a number never reads as a signed one. A row starting with a backslash is git's note about the
/// row above (`\ No newline at end of file`): the backslash is no sign to replace, so it draws as is.
fn spaced_diff_row(row: &str, sign: char) -> String {
    if row.starts_with('\\') {
        return row.to_owned();
    }
    let rest = row.get(1..).unwrap_or_default();
    let after_pad = rest.trim_start_matches(' ');
    let pad = rest.len() - after_pad.len();
    let digits = after_pad.bytes().take_while(u8::is_ascii_digit).count();
    let gutter = pad + digits;
    if digits > 0 && rest[gutter..].starts_with(' ') {
        format!("{sign} {} {}", &rest[..gutter], &rest[gutter + 1..])
    } else {
        format!("{sign} {rest}")
    }
}

/// The least width of the redesign's right-aligned line number gutter; a longer number widens it
/// for every row of the diff.
const DIFF_MIN_NUMBER_WIDTH: usize = 4;

/// The rows of a display diff: the sign in its own column, each row in the colour of its line kind
/// and an added or removed row on its background. Under the redesign an added or removed row is
/// tinted behind its sign and text, and every numbered row carries a right-aligned line number
/// gutter before the sign.
pub(super)
fn diff_rows(text: &str, look: &Look) -> Vec<BodyRow> {
    if look.redesign {
        return redesign_diff_rows(text, look);
    }
    text.lines()
        .map(|row| {
            let (row, _) = source_row(row);
            let row = row.as_ref();
            let kind = classify_diff_line(row);
            let (colour, bg, sign) = match kind {
                DiffLineKind::Added => (look.theme.diff_add, Some(look.theme.diff_add_bg), '+'),
                DiffLineKind::Removed => {
                    (look.theme.diff_remove, Some(look.theme.diff_remove_bg), '-')
                }
                DiffLineKind::Context => (look.theme.diff_context, None, ' '),
            };
            BodyRow {
                lead: String::new(),
                lead_colour: colour,
                text: spaced_diff_row(row, sign),
                colour,
                bg,
                context: kind == DiffLineKind::Context,
                target: None,
            }
        })
        .collect()
}

/// The redesign's numbered diff rows. Line numbers come from each display-diff row when it carries
/// one, from a `@@` hunk header when present, and otherwise from 1 for the block, advancing the old
/// and new sides separately.
fn redesign_diff_rows(text: &str, look: &Look) -> Vec<BodyRow> {
    let mut old_line = 1usize;
    let mut new_line = 1usize;
    // Each row with its number; the leads are written once the widest number is known.
    let rows: Vec<(Option<usize>, BodyRow)> = text
        .lines()
        .map(|row| {
            let (row, line) = source_row(row);
            let row = row.as_ref();
            // A row that is no line of the file: no sign, no background and no line number.
            let unnumbered = |text: String| BodyRow {
                lead: String::new(),
                lead_colour: look.theme.diff_context,
                text,
                colour: look.theme.diff_context,
                bg: None,
                context: true,
                target: None,
            };
            if let Some((old, new)) = hunk_header_start(row) {
                old_line = old;
                new_line = new;
                return (None, unnumbered(format!("  {}", row.trim_start())));
            }
            // `\ No newline at end of file`: drawn as git wrote it, and it advances neither side.
            if row.starts_with('\\') {
                return (None, unnumbered(row.to_owned()));
            }
            let kind = classify_diff_line(row);
            let sign = match kind {
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
                DiffLineKind::Context => ' ',
            };
            let (colour, bg) = match kind {
                DiffLineKind::Added => (look.theme.diff_add, Some(look.theme.diff_add_bg)),
                DiffLineKind::Removed => {
                    (look.theme.diff_remove, Some(look.theme.diff_remove_bg))
                }
                DiffLineKind::Context => (look.theme.diff_context, None),
            };
            let (embedded, content) = match line {
                Some(line) => (None, line),
                None => diff_row_parts(row),
            };
            let skip_row = line.is_none()
                && kind == DiffLineKind::Context
                && embedded.is_none()
                && content.trim_start().starts_with("...");
            let number = if skip_row {
                None
            } else if let Some(number) = embedded {
                sync_line_numbers(&mut old_line, &mut new_line, kind, number);
                Some(number)
            } else {
                Some(next_line_number(&mut old_line, &mut new_line, kind))
            };
            let text = if skip_row {
                format!("{sign} {}", content.trim_start())
            } else {
                format!("{sign} {content}")
            };
            let body = BodyRow {
                lead: String::new(),
                lead_colour: look.theme.diff_context,
                text,
                colour,
                bg,
                context: kind == DiffLineKind::Context,
                target: None,
            };
            (number, body)
        })
        .collect();
    let width = rows
        .iter()
        .filter_map(|(number, _)| number.and_then(usize::checked_ilog10))
        .max()
        .map_or(0, |log| log as usize + 1)
        .max(DIFF_MIN_NUMBER_WIDTH);
    rows.into_iter()
        .map(|(number, mut row)| {
            row.lead = match number {
                Some(number) => format!("{number:>width$} "),
                None => " ".repeat(width + 1),
            };
            row
        })
        .collect()
}

/// The optional line number a display-diff row already carries after its sign, and the line text
/// after that number (or after the sign when it carries none).
fn diff_row_parts(row: &str) -> (Option<usize>, &str) {
    let rest = row.get(1..).unwrap_or_default();
    let after_pad = rest.trim_start_matches(' ');
    let pad = rest.len() - after_pad.len();
    let digits = after_pad.bytes().take_while(u8::is_ascii_digit).count();
    let gutter = pad + digits;
    if digits > 0 && rest[gutter..].starts_with(' ') {
        if let Ok(number) = after_pad[..digits].parse::<usize>() {
            return (Some(number), &rest[gutter + 1..]);
        }
    }
    (None, rest)
}

/// The old and new start lines of a `@@ -old,count +new,count @@` hunk header.
fn hunk_header_start(row: &str) -> Option<(usize, usize)> {
    let rest = row.strip_prefix("@@")?;
    let close = rest.find("@@")?;
    let mut tokens = rest[..close].split_whitespace();
    let old = hunk_range_start(tokens.next()?, '-')?;
    let new = hunk_range_start(tokens.next()?, '+')?;
    Some((old, new))
}

fn hunk_range_start(token: &str, sign: char) -> Option<usize> {
    token
        .strip_prefix(sign)?
        .split(',')
        .next()?
        .parse::<usize>()
        .ok()
}

/// Keeps the fallback counters in step after an explicit display-diff line number.
fn sync_line_numbers(old: &mut usize, new: &mut usize, kind: DiffLineKind, number: usize) {
    match kind {
        DiffLineKind::Added => *new = number + 1,
        DiffLineKind::Removed => *old = number + 1,
        DiffLineKind::Context => {
            let delta = new.saturating_sub(*old);
            *old = number + 1;
            *new = old.saturating_add(delta);
        }
    }
}

/// The next line number for a row that carries none, advancing its side.
fn next_line_number(old: &mut usize, new: &mut usize, kind: DiffLineKind) -> usize {
    match kind {
        DiffLineKind::Added => {
            let number = *new;
            *new = number + 1;
            number
        }
        DiffLineKind::Removed => {
            let number = *old;
            *old = number + 1;
            number
        }
        DiffLineKind::Context => {
            let number = *old;
            *old = number + 1;
            *new = new.saturating_add(1);
            number
        }
    }
}

/// The kind of one display-diff row, which picks its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffLineKind {
    Added,
    Removed,
    Context,
}

/// Classifies one row of the edit card's display diff. A row starts with `+` for an added line,
/// `-` for a removed one, and a space for a context or skip row. The display diff carries no file
/// headers, so no `+++` or `---` row reaches here.
fn classify_diff_line(row: &str) -> DiffLineKind {
    match row.as_bytes().first() {
        Some(b'+') => DiffLineKind::Added,
        Some(b'-') => DiffLineKind::Removed,
        _ => DiffLineKind::Context,
    }
}
