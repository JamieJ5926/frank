//! Bracketed-paste handling for the chat draft.
//! A large paste is stored here and the draft shows a marker instead, such as
//! `[paste #1 +40 lines]`. Donor behaviour: the TypeScript terminal UI `packages/tui/src/components/editor.ts`
//! (`#sanitizePastedText`, `#expandPasteMarkers`), with the thresholds and marker text from
//! the TypeScript terminal UI at commit 746d995 `packages/tui/src/components/editor.ts:1301-1313`. The tmux control-byte
//! decode follows the TypeScript terminal UI at commit 818dd42b73 `packages/tui/src/bracketed-paste.ts`.

use std::ops::Range;

const MARKER_PREFIX: &str = "[paste #";

/// One stored paste. Its marker text is built once, when the paste is stored.
#[derive(Debug, Clone)]
struct Paste {
    marker: String,
    content: String,
}

/// Stored pastes. The paste with index `i` has id `i + 1`.
#[derive(Debug, Default, Clone)]
pub struct Pastes {
    pastes: Vec<Paste>,
    /// A multi-line paste with more lines than this collapses to a `+N lines` marker.
    marker_lines: usize,
    /// A paste with more characters than this collapses to a `N chars` marker.
    marker_chars: usize,
}

impl Pastes {
    /// An empty registry with no marker sizes yet; `set_marker` sets them before any paste.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the thresholds from `tui.pasteMarkerLines` and `tui.pasteMarkerChars`.
    pub fn set_marker(&mut self, lines: usize, chars: usize) {
        self.marker_lines = lines;
        self.marker_chars = chars;
    }

    /// Takes `other`'s stored pastes, keeping this registry's marker sizes.
    pub fn adopt(&mut self, other: Self) {
        self.pastes = other.pastes;
    }

    /// Store `text` when it is marker sized and return what the draft inserts: that paste's
    /// marker. Otherwise return `text` unchanged. `text` is already clean.
    pub fn collapse(&mut self, text: String) -> String {
        if !self.is_marker_sized(&text) {
            return text;
        }
        let id = self.pastes.len() + 1;
        let marker = self.marker_for(id, &text);
        self.pastes.push(Paste {
            marker: marker.clone(),
            content: text,
        });
        marker
    }

    /// `text` with every known marker replaced by its content, one left-to-right pass.
    #[must_use]
    pub fn expand(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for (range, content) in self.known_markers(text) {
            out.push_str(&text[last..range.start]);
            out.push_str(content);
            last = range.end;
        }
        out.push_str(&text[last..]);
        out
    }

    /// Byte ranges of the known markers inside one line, left to right.
    #[must_use]
    pub fn spans(&self, line: &str) -> Vec<Range<usize>> {
        self.known_markers(line)
            .into_iter()
            .map(|(range, _)| range)
            .collect()
    }

    pub fn clear(&mut self) {
        self.pastes.clear();
    }

    fn is_marker_sized(&self, text: &str) -> bool {
        (self.marker_lines > 0 && line_count(text) > self.marker_lines)
            || (self.marker_chars > 0 && text.chars().count() > self.marker_chars)
    }

    fn marker_for(&self, id: usize, text: &str) -> String {
        let lines = line_count(text);
        if self.marker_lines > 0 && lines > self.marker_lines {
            format!("[paste #{id} +{lines} lines]")
        } else {
            format!("[paste #{id} {} chars]", text.chars().count())
        }
    }

    /// Known markers in `text`, left to right and non-overlapping, with the content each stands for.
    fn known_markers<'a>(&'a self, text: &str) -> Vec<(Range<usize>, &'a str)> {
        let mut found = Vec::new();
        let mut from = 0;
        while let Some(offset) = text[from..].find(MARKER_PREFIX) {
            let start = from + offset;
            match self.marker_at(text, start) {
                Some((end, content)) => {
                    found.push((start..end, content));
                    from = end;
                }
                None => from = start + 1,
            }
        }
        found
    }

    /// The live paste whose marker starts at `start` in `text`, as (end offset, content).
    fn marker_at<'a>(&'a self, text: &str, start: usize) -> Option<(usize, &'a str)> {
        let id_start = start + MARKER_PREFIX.len();
        let digits = text[id_start..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        let id: usize = text[id_start..id_start + digits].parse().ok()?;
        let paste = self.pastes.get(id.checked_sub(1)?)?;
        text[start..]
            .starts_with(paste.marker.as_str())
            .then(|| (start + paste.marker.len(), paste.content.as_str()))
    }
}

/// Terminal paste text, ready for the draft: CRLF or lone CR to LF, tabs to four spaces, control
/// characters except newline dropped, and tmux's re-encoded control bytes decoded back.
#[must_use]
pub fn clean(text: &str) -> String {
    let decoded = decode_reencoded_controls(text);
    let mut out = String::with_capacity(decoded.len());
    let mut chars = decoded.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// `clean`, then every newline and carriage return dropped, for a one-line filter or query.
#[must_use]
pub fn clean_line(text: &str) -> String {
    clean(text)
        .chars()
        .filter(|c| !matches!(c, '\n' | '\r'))
        .collect()
}

/// tmux re-encodes a control key in a paste as `ESC[<letter>;5u` or `ESC[27;5;<letter>~`; turn
/// either back into the control byte.
fn decode_reencoded_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        match reencoded_control(after) {
            Some((letter, len)) => {
                out.push(char::from(letter & 0x1f));
                rest = &after[len..];
            }
            None => {
                out.push_str("\x1b[");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The letter and the byte length of a re-encoded control at the start of `after`, the text that
/// follows `ESC[`.
fn reencoded_control(after: &str) -> Option<(u8, usize)> {
    if let Some(xterm) = after.strip_prefix("27;5;") {
        let digits = xterm.bytes().take_while(u8::is_ascii_digit).count();
        let letter = xterm[..digits]
            .parse::<u8>()
            .ok()
            .filter(u8::is_ascii_alphabetic)?;
        return xterm[digits..]
            .starts_with('~')
            .then(|| (letter, "27;5;".len() + digits + 1));
    }
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    let letter = after[..digits]
        .parse::<u8>()
        .ok()
        .filter(u8::is_ascii_alphabetic)?;
    after[digits..]
        .starts_with(";5u")
        .then(|| (letter, digits + 3))
}

fn line_count(text: &str) -> usize {
    text.lines().count()
}
