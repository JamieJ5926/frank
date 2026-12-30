//! The output minimiser: a progress line keeps its last frame, and a run of identical lines
//! collapses to one line with its count.

use std::borrow::Cow;
use std::iter::Peekable;
use std::str::Chars;

/// The bash output minimizer: one pass over the decoded tail text, run before truncation when
/// `bash.minify.enabled` is on. Each line keeps the frame after its last carriage return, without
/// its escape sequences. A run of `threshold` or more identical lines collapses to one line with
/// its count, but only when the marker costs less than the lines it replaces. A run of blank lines
/// collapses to one blank line, with no count. `first_run_open` says the tail was cut from the
/// front, so a leading run may continue into bytes that were dropped and its count is a lower bound.
pub(super) fn minimize(text: &str, threshold: usize, first_run_open: bool) -> String {
    let (body, trailing_newline) = match text.strip_suffix('\n') {
        Some(body) => (body, true),
        None => (text, false),
    };
    let lines: Vec<Cow<'_, str>> = body.split('\n').map(clean_line).collect();
    let mut out = String::with_capacity(text.len());
    let mut sep = "";
    let mut start = 0;
    while start < lines.len() {
        let line = &lines[start];
        let run = lines[start..]
            .iter()
            .take_while(|next| *next == line)
            .count();
        let plus = if first_run_open && start == 0 {
            "+"
        } else {
            ""
        };
        let marker = (run >= threshold).then(|| format!(" [repeated {run}{plus} times]"));
        // A collapse replaces `run` copies of `line`, each with its newline, by one copy and the
        // marker. It must save bytes, so the output never grows.
        let (shown, marker) = match marker {
            Some(_) if line.is_empty() => (1, None),
            Some(marker) if (run - 1) * (line.len() + 1) > marker.len() => (1, Some(marker)),
            _ => (run, None),
        };
        for next in &lines[start..start + shown] {
            out.push_str(sep);
            out.push_str(next);
            sep = "\n";
        }
        if let Some(marker) = marker {
            out.push_str(&marker);
        }
        start += run;
    }
    if trailing_newline {
        out.push('\n');
    }
    out
}

/// A line's last carriage-return frame, with its escape sequences removed.
fn clean_line(line: &str) -> Cow<'_, str> {
    // A carriage return that ends the line is the CRLF terminator, not a progress overwrite.
    let line = line.strip_suffix('\r').unwrap_or(line);
    strip_escapes(line.rsplit_once('\r').map_or(line, |(_, frame)| frame))
}

/// `text` without its ECMA-48 escape sequences.
fn strip_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            skip_escape(&mut chars);
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Consumes the escape sequence whose ESC was just read. CSI ends at its final byte; OSC, DCS, PM,
/// APC and SOS end at BEL or ESC \; any other escape takes its intermediate bytes and one final byte.
fn skip_escape(chars: &mut Peekable<Chars<'_>>) {
    if chars.next_if_eq(&'[').is_some() {
        chars.find(|c| ('\u{40}'..='\u{7e}').contains(c));
    } else if chars
        .next_if(|c| matches!(*c, ']' | 'P' | '^' | '_' | 'X'))
        .is_some()
    {
        while let Some(c) = chars.next() {
            if c == '\u{7}' {
                break;
            }
            if c == '\u{1b}' {
                chars.next_if_eq(&'\\');
                break;
            }
        }
    } else {
        while chars
            .next_if(|c| ('\u{20}'..='\u{2f}').contains(c))
            .is_some()
        {}
        chars.next_if(|c| ('\u{30}'..='\u{7e}').contains(c));
    }
}
