//! `/annotate`: an overlay over the uncommitted diff, one file and hunk at a time. A note is
//! attached to the hunk under the cursor and printed when the overlay closes; nothing is written.

use frank_tui_chat::chat::Look;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};

use crate::state::{ChatState, Overlay};

/// The open `/annotate` overlay: the parsed diff, where the cursor is, and the notes taken.
#[derive(Debug)]
pub struct AnnotateView {
    files: Vec<AnnotateFile>,
    file: usize,
    hunk: usize,
    /// Where Page Up and Page Down left the view's first row: a line of the painted diff and a
    /// wrapped row within it. `None` while the view follows the marked hunk.
    top: Option<(usize, usize)>,
    /// Page keys the next paint has yet to apply, `true` for down: only the paint knows the view's size.
    pages: Vec<bool>,
    note: Option<String>,
    notes: Vec<Note>,
}

#[derive(Debug)]
struct AnnotateFile {
    path: String,
    hunks: Vec<Hunk>,
}

#[derive(Debug)]
struct Hunk {
    header: String,
    rows: Vec<String>,
}

#[derive(Debug)]
struct Note {
    file: usize,
    hunk: usize,
    text: String,
}

/// What one key does to the overlay.
#[derive(Debug, PartialEq, Eq)]
pub enum AnnotateFlow {
    Handled,
    Close,
}

impl AnnotateView {
    /// Parses `git diff` output into files and hunks. A file starts at a `diff --git` row; its path
    /// comes from `+++ b/<path>`, else `--- a/<path>` for a deletion, else the header's third word.
    /// A merge in progress emits `diff --cc <path>` sections instead, taken as files with hunks at
    /// `@@@ `.
    pub fn parse(diff: &str) -> Self {
        let mut files = Vec::new();
        let mut current: Option<AnnotateFile> = None;
        let mut hunk: Option<Hunk> = None;
        for line in diff.lines() {
            let path = if let Some(rest) = line
                .strip_prefix("diff --cc ")
                .or_else(|| line.strip_prefix("diff --combined "))
            {
                Some(rest.trim().to_owned())
            } else if line.starts_with("diff --git ") {
                Some(header_path(line))
            } else {
                None
            };
            if let Some(path) = path {
                if let Some(row) = hunk.take()
                    && let Some(file) = current.as_mut()
                {
                    file.hunks.push(row);
                }
                if let Some(file) = current.take() {
                    files.push(file);
                }
                current = Some(AnnotateFile {
                    path,
                    hunks: Vec::new(),
                });
                continue;
            }
            let Some(file) = current.as_mut() else {
                continue;
            };
            if line.starts_with("@@ ") || line.starts_with("@@@ ") {
                if let Some(row) = hunk.take() {
                    file.hunks.push(row);
                }
                hunk = Some(Hunk {
                    header: line.to_owned(),
                    rows: Vec::new(),
                });
                continue;
            }
            if hunk.is_none() {
                if let Some(path) = line
                    .strip_prefix("--- ")
                    .or_else(|| line.strip_prefix("+++ "))
                    .filter(|path| *path != "/dev/null")
                {
                    // A path with a space ends in git's disambiguation TAB.
                    file.path = strip_prefix(path.split('\t').next().unwrap_or(path));
                } else if let Some(rest) = line
                    .strip_prefix("rename ")
                    .or_else(|| line.strip_prefix("copy "))
                {
                    // A rename with no content change has no ---/+++ rows to name the file.
                    if let Some(path) = rest.strip_prefix("from ").or_else(|| rest.strip_prefix("to ")) {
                        file.path = unquote(path);
                    }
                }
                continue;
            }
            if let Some(row) = hunk.as_mut() {
                row.rows.push(line.to_owned());
            }
        }
        if let Some(row) = hunk.take()
            && let Some(file) = current.as_mut()
        {
            file.hunks.push(row);
        }
        if let Some(file) = current.take() {
            files.push(file);
        }
        Self {
            files,
            file: 0,
            hunk: 0,
            top: None,
            pages: Vec::new(),
            note: None,
            notes: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Opens the overlay over the chat.
    pub fn open(self, state: &mut ChatState) {
        state.overlay = Overlay::Annotate(Box::new(self));
    }

    /// One key press. Note entry takes every key until Enter or Escape leaves it.
    pub fn on_key(&mut self, key: &KeyEvent) -> AnnotateFlow {
        if let Some(buffer) = self.note.as_mut() {
            match key.code {
                KeyCode::Enter => {
                    let text = std::mem::take(buffer);
                    self.notes.push(Note {
                        file: self.file,
                        hunk: self.hunk,
                        text,
                    });
                    self.note = None;
                }
                KeyCode::Esc => self.note = None,
                KeyCode::Backspace => {
                    buffer.pop();
                }
                KeyCode::Char(ch) => buffer.push(ch),
                _ => {}
            }
            return AnnotateFlow::Handled;
        }
        match key.code {
            KeyCode::Char('j') => {
                if self.file + 1 < self.files.len() {
                    self.file += 1;
                }
                self.reset_position();
            }
            KeyCode::Char('k') => {
                self.file = self.file.saturating_sub(1);
                self.reset_position();
            }
            KeyCode::Down => {
                if let Some(file) = self.files.get(self.file)
                    && self.hunk + 1 < file.hunks.len()
                {
                    self.hunk += 1;
                }
                self.follow_mark();
            }
            KeyCode::Up => {
                self.hunk = self.hunk.saturating_sub(1);
                self.follow_mark();
            }
            KeyCode::PageDown => self.pages.push(true),
            KeyCode::PageUp => self.pages.push(false),
            KeyCode::Char('a') => {
                if self
                    .files
                    .get(self.file)
                    .is_some_and(|file| !file.hunks.is_empty())
                {
                    self.note = Some(String::new());
                }
            }
            KeyCode::Char('q') | KeyCode::Esc => return AnnotateFlow::Close,
            _ => {}
        }
        AnnotateFlow::Handled
    }

    fn reset_position(&mut self) {
        self.hunk = 0;
        self.follow_mark();
    }

    fn follow_mark(&mut self) {
        self.top = None;
        self.pages.clear();
    }

    /// The notes as one notice, grouped by the hunk each names. `None` when none were taken.
    pub fn finish_text(&self) -> Option<String> {
        if self.notes.is_empty() {
            return None;
        }
        let mut text = String::from("annotate notes:");
        let mut groups: Vec<(usize, usize)> = Vec::new();
        for note in &self.notes {
            if !groups.contains(&(note.file, note.hunk)) {
                groups.push((note.file, note.hunk));
            }
        }
        for (file, hunk) in groups {
            let Some(target) = self.files.get(file) else {
                continue;
            };
            let header = target.hunks.get(hunk).map_or("", |row| row.header.as_str());
            text.push_str(&format!("\n{} {}", target.path, header));
            for note in self
                .notes
                .iter()
                .filter(|note| note.file == file && note.hunk == hunk)
            {
                text.push_str(&format!("\n  - {}", note.text));
            }
        }
        Some(text)
    }

    /// Paints the current file's hunks over `area`, with the cursor hunk marked. When the marked
    /// hunk's header would fall below the view, the view starts at that hunk. Page keys move from
    /// there by the view's height less one row, down no further than the last screenful.
    pub fn paint(&mut self, frame: &mut Frame<'_>, area: Rect, look: &Look) {
        frame.render_widget(Clear, area);
        let path = self
            .files
            .get(self.file)
            .map_or("", |file| file.path.as_str());
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Indexed(look.theme.panel_border)))
            .title(format!(
                "annotate — {path} ({}/{})",
                self.file + 1,
                self.files.len()
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let mut lines = Vec::new();
        let mut marked = 0;
        if let Some(file) = self.files.get(self.file) {
            for (index, hunk) in file.hunks.iter().enumerate() {
                let marker = if index == self.hunk { "> " } else { "  " };
                if index == self.hunk {
                    marked = lines.len();
                }
                lines.push(Line::from(Span::styled(
                    format!("{marker}{}", hunk.header),
                    Style::default().fg(Color::Indexed(look.theme.diff_context)),
                )));
                // Every row ends in a newline: the painter splits on `lines()`, which would drop
                // an empty last row from rows that are only joined.
                let mut rows = String::new();
                for row in &hunk.rows {
                    rows.push_str(row);
                    rows.push('\n');
                }
                lines.extend(frank_tui_chat::chat::tool_card::diff_lines(&rows, look));
                for note in self
                    .notes
                    .iter()
                    .filter(|note| note.file == self.file && note.hunk == index)
                {
                    lines.push(Line::from(Span::styled(
                        format!("  note: {}", note.text),
                        Style::default().fg(Color::Indexed(look.theme.tool_more)),
                    )));
                }
            }
        }
        // Every line takes at least one row, so a header `marked` lines down cannot start above the
        // view's last row when `marked` reaches it, and only a shorter run is worth probing.
        let mut top = self.top.unwrap_or_else(|| {
            let below = marked > 0
                && (marked >= usize::from(inner.height.saturating_sub(1))
                    || !last_line_shows(&lines[..=marked], inner));
            (if below { marked } else { 0 }, 0)
        });
        if !inner.is_empty() {
            // A wider view wraps the top line into fewer rows.
            if top.1 > 0 {
                top.1 = top
                    .1
                    .min(wrapped_rows(&lines[top.0], inner.width).saturating_sub(1));
            }
            if !self.pages.is_empty() {
                top = paged(&lines, inner, top, &self.pages);
                self.top = Some(top);
                self.pages.clear();
            }
        }
        lines.drain(..top.0);
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((u16::try_from(top.1).unwrap_or(u16::MAX), 0)),
            inner,
        );
        if let Some(note) = &self.note
            && inner.height > 0
        {
            let row = Rect {
                y: inner.y + inner.height - 1,
                height: 1,
                ..inner
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    format!("note: {note}"),
                    Style::default().fg(Color::Indexed(look.theme.tool_more)),
                ))),
                row,
            );
        }
    }
}

impl ChatState {
    /// Takes the open annotate view out of the state for one frame, as `take_plan_review` does.
    pub fn take_annotate(&mut self) -> Option<Box<AnnotateView>> {
        match std::mem::replace(&mut self.overlay, Overlay::Closed) {
            Overlay::Annotate(view) => Some(view),
            other => {
                self.overlay = other;
                None
            }
        }
    }

    /// Puts back a view `take_annotate` took.
    pub fn restore_annotate(&mut self, view: Box<AnnotateView>) {
        self.overlay = Overlay::Annotate(view);
    }

    /// Closes the overlay.
    pub fn close_annotate(&mut self) {
        self.overlay = Overlay::Closed;
    }
}

/// Whether the last of `lines`, wrapped as the overlay draws them from the top, starts above the
/// view's last row. Ratatui keeps its wrapped row count private, so the lines are drawn off screen
/// with the last one tagged by a modifier no diff row carries.
fn last_line_shows(lines: &[Line<'_>], view: Rect) -> bool {
    let area = Rect::new(0, 0, view.width, view.height.saturating_sub(1));
    let mut probe = lines.to_vec();
    if let Some(last) = probe.last_mut() {
        last.style = last.style.add_modifier(Modifier::HIDDEN);
    }
    let mut buffer = Buffer::empty(area);
    Paragraph::new(probe)
        .wrap(Wrap { trim: false })
        .render(area, &mut buffer);
    buffer
        .content
        .iter()
        .any(|cell| cell.modifier.contains(Modifier::HIDDEN))
}

/// The view's top after `pages` from `top`. A page is the view's height less one row of overlap.
/// Page Down stops once the last row shows, and measures only the rows it passes and the last
/// screenful.
fn paged(
    lines: &[Line<'_>],
    view: Rect,
    mut top: (usize, usize),
    pages: &[bool],
) -> (usize, usize) {
    let height = usize::from(view.height);
    let step = height.saturating_sub(1).max(1);
    let last = rows_up(lines, view.width, (lines.len(), 0), height);
    for &down in pages {
        top = if down {
            // A view already past `last`, on a late hunk, stays where it is.
            rows_down(lines, view.width, top, step).min(last.max(top))
        } else {
            rows_up(lines, view.width, top, step)
        };
    }
    top
}

/// The position `rows` screen rows below `(line, row)`.
fn rows_down(
    lines: &[Line<'_>],
    width: u16,
    (mut line, row): (usize, usize),
    rows: usize,
) -> (usize, usize) {
    let mut row = row + rows;
    while let Some(current) = lines.get(line) {
        let height = wrapped_rows(current, width);
        if row < height {
            break;
        }
        row -= height;
        line += 1;
    }
    (line, row)
}

/// The position `rows` screen rows above `(line, row)`, or the first row.
fn rows_up(
    lines: &[Line<'_>],
    width: u16,
    (mut line, mut row): (usize, usize),
    mut rows: usize,
) -> (usize, usize) {
    while rows > row && line > 0 {
        rows -= row;
        line -= 1;
        row = wrapped_rows(&lines[line], width);
    }
    (line, row.saturating_sub(rows))
}

/// The screen rows `line` takes at `width`, which is not zero. Drawn off screen with a tagged line
/// after it, for the reason `last_line_shows` gives.
fn wrapped_rows(line: &Line<'_>, width: u16) -> usize {
    let mut height = u16::try_from(line.width() / usize::from(width) * 2 + 4).unwrap_or(u16::MAX);
    loop {
        let area = Rect::new(0, 0, width, height);
        let end = Line::styled("x", Style::default().add_modifier(Modifier::HIDDEN));
        let mut buffer = Buffer::empty(area);
        Paragraph::new(vec![line.clone(), end])
            .wrap(Wrap { trim: false })
            .render(area, &mut buffer);
        let tagged = buffer
            .content
            .iter()
            .position(|cell| cell.modifier.contains(Modifier::HIDDEN));
        if let Some(cell) = tagged {
            return cell / usize::from(width);
        }
        if height == u16::MAX {
            return usize::from(height);
        }
        height = height.saturating_mul(2);
    }
}

/// The old path of a `diff --git a/x b/x` row. Git quotes only unusual paths, so the header's two
/// halves split at the ` b/` whose left side equals the right; anything else falls back to the
/// first ` b/`, and a rename is re-named by its `rename from` row.
fn header_path(line: &str) -> String {
    let Some(rest) = line.strip_prefix("diff --git ") else {
        return String::new();
    };
    let quoted = rest.strip_prefix('"');
    if let Some(quoted) = quoted {
        // `"a/<path>"`: the closing quote is the first one no backslash escapes.
        let bytes = quoted.as_bytes();
        let mut i = 0;
        let end = loop {
            match bytes.get(i) {
                Some(b'\\') => i += 2,
                Some(b'"') => break i,
                Some(_) => i += 1,
                None => return strip_prefix(quoted),
            }
        };
        return strip_prefix(&c_unescape(&quoted[..end]));
    }
    let Some(old) = rest.strip_prefix("a/") else {
        return String::new();
    };
    // Char boundaries only: a byte offset would land inside a multi-byte character.
    let split = old
        .char_indices()
        .skip(1)
        .find(|&(i, _)| old[i..].starts_with(" b/") && old[..i] == old[i + 3..])
        .map(|(i, _)| i);
    let path = match split {
        Some(i) => &old[..i],
        None => old.split(" b/").next().unwrap_or(old),
    };
    unquote(path)
}

fn strip_prefix(path: &str) -> String {
    let path = unquote(path);
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(&path)
        .to_owned()
}

/// The path as git wrote it: a trailing disambiguation TAB trimmed, and a C-quoted path unescaped.
fn unquote(path: &str) -> String {
    let path = path.trim_end_matches('\t');
    if path.starts_with('"') && path.len() >= 2 && path.ends_with('"') {
        c_unescape(&path[1..path.len() - 1])
    } else {
        path.to_owned()
    }
}

/// Git's C unescaping of a quoted path: `\nnn` bytes, `\\`, `\"`, `\t`, `\n`, `\r`.
fn c_unescape(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        match bytes.get(i) {
            Some(b'n') => {
                out.push(b'\n');
                i += 1;
            }
            Some(b't') => {
                out.push(b'\t');
                i += 1;
            }
            Some(b'r') => {
                out.push(b'\r');
                i += 1;
            }
            Some(b'"') => {
                out.push(b'"');
                i += 1;
            }
            Some(b'\\') => {
                out.push(b'\\');
                i += 1;
            }
            Some(b) if b.is_ascii_digit() => {
                let start = i;
                while i < bytes.len() && i - start < 3 && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let oct = u8::from_str_radix(&String::from_utf8_lossy(&bytes[start..i]), 8);
                out.push(oct.unwrap_or(b'?'));
            }
            Some(b) => {
                out.push(*b);
                i += 1;
            }
            None => {}
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

