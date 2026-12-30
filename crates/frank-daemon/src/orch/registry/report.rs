//! The report column's clip: the first non-empty line `lanes.tsv` keeps of a lane's report, and
//! whether a stored report field is a body that column should not hold.

use frank_lanes::children::one_line;

/// The clip `Lane::report` keeps of a report: its first non-empty line, as `one_line` clips it.
pub(crate) fn report_clip(report: Option<&str>) -> Option<String> {
    frank_fmt::text::first_nonblank_line(report?).and_then(clip_line)
}

fn clip_line(line: &str) -> Option<String> {
    if line.trim().is_empty() {
        return None;
    }
    let clip = one_line(line);
    (clip != "(empty error)").then_some(clip)
}

/// The first non-empty line of an escaped report field, unescaped only as far as `one_line` keeps
/// it: the scan stops at the line's end and as soon as the line outgrows the clip.
fn report_first_line(escaped: &str) -> Option<String> {
    let mut chars = escaped.chars();
    let mut line = String::new();
    let mut pushed = 0usize;
    while let Some(ch) = chars.next() {
        let ch = if ch == '\\' {
            match chars.next()? {
                't' => '\t',
                'n' => '\n',
                'r' => '\r',
                '\\' => '\\',
                _ => return None,
            }
        } else {
            ch
        };
        if line.is_empty() && ch.is_whitespace() {
            continue;
        }
        if ch == '\n' {
            break;
        }
        line.push(ch); pushed += 1;
        if !ch.is_whitespace() && pushed > 200 { break; }
    }
    Some(line)
}

fn has_escaped_break(escaped: &str) -> bool {
    let mut chars = escaped.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' && matches!(chars.next(), Some('n' | 'r')) {
            return true;
        }
    }
    false
}

/// The clip a report field decodes to: `None` for no report or an empty first line.
pub(super) fn report_field_clip(field: &str) -> Option<Option<String>> {
    if field == "n" {
        return Some(None);
    }
    let line = report_first_line(field.strip_prefix('s')?)?;
    Some(clip_line(&line))
}

/// True for a report field that holds a body `lanes.tsv` should not keep: an escaped line break
/// anywhere in it, or a first line longer than `one_line` keeps.
pub(crate) fn report_field_is_body(field: &str) -> bool {
    let Some(escaped) = field.strip_prefix('s') else {
        return false;
    };
    has_escaped_break(escaped)
        || report_first_line(escaped)
            .is_some_and(|line| one_line(&line).chars().count() < line.trim_end().chars().count())
}
