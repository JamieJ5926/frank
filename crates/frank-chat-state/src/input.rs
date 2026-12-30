//! The chat input buffer: lines of text, one cursor, and the emacs-style kill, yank, and undo
//! that the chat screen binds to keys. Columns are character indices; `byte_cursor` gives
//! the byte form the autocomplete provider expects.

use std::cell::Cell;
use std::collections::HashSet;
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use frank_tui::paste::{Pastes, clean};
use frank_tui::{
    KillRing, UndoStack, WordNavigation, WordSegment, find_word_backward, find_word_forward,
    word_segments,
};
use frank_tui_chat::chat::vim::VimState;

use crate::state::composer::{self, Message, Picture};

mod vim;

/// How many of the newest history entries keep their pictures. A picture block is at most
/// `read.maxImageBlockBytes` (9 MiB), so the 1000-entry history could otherwise hold gigabytes;
/// this bounds it to the pictures of ten messages.
const PICTURED_HISTORY: usize = 10;

#[derive(Debug, Clone)]
struct Snapshot {
    message: Message,
    row: usize,
    col: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct Draft {
    message: Message,
    pastes: Pastes,
}

/// A box set aside with its editing state: the query while the parked draft is edited, or a `/tree`
/// prompt's text while a picker is open over it.
#[derive(Debug)]
pub(crate) struct Query {
    text: Draft,
    row: usize,
    col: usize,
    undo: UndoStack<Snapshot>,
    typing: Option<(usize, usize)>,
    yanked: Option<(usize, usize)>,
    view_scroll: usize,
    history_position: Option<usize>,
    vim: VimState,
}

#[derive(Debug)]
pub struct InputBuffer {
    lines: Vec<String>,
    row: usize,
    col: usize,
    kill: KillRing,
    undo: UndoStack<Snapshot>,
    /// Cursor right after the last typed word char; a word char typed there joins the open undo unit.
    typing: Option<(usize, usize)>,
    /// Cursor right after the last yank; a yank-pop works only from there.
    yanked: Option<(usize, usize)>,
    /// First visual row the drawn box shows; the draw owns it.
    view_scroll: Cell<usize>,
    pastes: Pastes,
    /// The pictures of the draft's markers. With `lines` it is the draft's `Message`.
    pub(crate) pictures: Vec<Picture>,
    history: Vec<Draft>,
    history_position: Option<usize>,
    /// The draft the history search set aside while its picker borrows the input as its query.
    pub(crate) parked: Option<Draft>,
    /// The `/tree` prompt's box while a picker borrows the input over it.
    aside: Option<Query>,
    /// The vim mode and half-typed command. Every draft starts in Insert mode.
    vim: VimState,
    /// Bumped by every change to the text.
    edits: u64,
    /// (row, char column, byte offset) of the last cursor lookup. Any change to the text clears it.
    cursor_byte: Cell<Option<(usize, usize, usize)>>,
    /// Number of '@' in the whole draft, None until counted or after an untracked change.
    at_count: Cell<Option<usize>>,
}

impl Default for InputBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl InputBuffer {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
            row: 0,
            col: 0,
            kill: KillRing::new(),
            undo: UndoStack::new(),
            typing: None,
            yanked: None,
            view_scroll: Cell::new(0),
            pastes: Pastes::new(),
            pictures: Vec::new(),
            history: Vec::new(),
            history_position: None,
            parked: None,
            aside: None,
            vim: VimState::new(),
            edits: 0,
            cursor_byte: Cell::new(None),
            at_count: Cell::new(None),
        }
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    /// The first visual row the box shows, for the draw to read and write.
    pub fn view_scroll(&self) -> &Cell<usize> {
        &self.view_scroll
    }

    /// (line index, column in characters).
    pub fn cursor(&self) -> (usize, usize) {
        (self.row, self.col)
    }

    /// (line index, column in bytes). The autocomplete provider works in byte columns.
    pub fn byte_cursor(&self) -> (usize, usize) {
        (self.row, self.cursor_byte_at(self.row, self.col))
    }

    /// Counts every change to the text. A reader that caches work on the text compares it.
    pub fn edits(&self) -> u64 {
        self.edits
    }

    /// Whether the draft holds an '@'. Counted once, then kept exact across typed characters.
    pub fn has_at(&self) -> bool {
        let count = match self.at_count.get() {
            Some(count) => count,
            None => {
                let count = self
                    .lines
                    .iter()
                    .map(|line| line.matches('@').count())
                    .sum();
                self.at_count.set(Some(count));
                count
            }
        };
        count > 0
    }

    /// Every change to the text goes through here, so the caches and the edit count see it.
    fn lines_mut(&mut self) -> &mut Vec<String> {
        self.edits += 1;
        self.cursor_byte.set(None);
        self.at_count.set(None);
        &mut self.lines
    }

    /// Byte offset of char column `col` on `row`, walking from the cached offset when at/before
    /// `col` on the same row, so typing at the cursor does not rescan the line.
    fn cursor_byte_at(&self, row: usize, col: usize) -> usize {
        let line = &self.lines[row];
        let (from_col, from_byte) = match self.cursor_byte.get() {
            Some((cached_row, cached_col, byte)) if cached_row == row && cached_col <= col => {
                (cached_col, byte)
            }
            _ => (0, 0),
        };
        let byte = from_byte + byte_index(&line[from_byte..], col - from_col);
        self.cursor_byte.set(Some((row, col, byte)));
        byte
    }

    pub fn insert_char(&mut self, c: char) {
        let word = !c.is_whitespace();
        if !(word && self.typing == Some((self.row, self.col))) {
            self.snapshot();
        }
        self.insert_raw(c.encode_utf8(&mut [0; 4]));
        self.typing = word.then_some((self.row, self.col));
    }

    pub fn insert_newline(&mut self) {
        self.snapshot();
        self.insert_raw("\n");
    }

    /// Sets the paste marker sizes (`tui.pasteMarkerLines`/`Chars`).
    pub fn set_paste_marker(&mut self, lines: usize, chars: usize) {
        self.pastes.set_marker(lines, chars);
    }

    /// Inserts terminal paste text; a marker-size paste inserts its marker.
    pub fn insert_paste(&mut self, text: &str) {
        let text = clean(text);
        if text.is_empty() {
            return;
        }
        let inserted = self.pastes.collapse(text);
        self.snapshot();
        self.insert_raw(&inserted);
    }

    /// Inserts `text` as typed, with no marker.
    pub fn insert_text(&mut self, text: &str) {
        self.snapshot();
        self.insert_raw(text);
    }

    /// The text with each paste marker replaced by its pasted content. This is what a message sends.
    pub fn expanded(&self) -> String {
        self.pastes.expand(&self.lines.join("\n"))
    }

    /// Replaces every paste marker with its pasted text, in place, cursor to end. A draft with no
    /// marker is left alone. The registry keeps its entries, so an undo back to a marker expands it.
    pub fn expand_pastes(&mut self) {
        let expanded = self.expanded();
        if expanded == self.lines.join("\n") {
            return;
        }
        let lines: Vec<String> = expanded.split('\n').map(str::to_owned).collect();
        self.snapshot();
        self.row = lines.len() - 1;
        self.col = char_len(&lines[self.row]);
        *self.lines_mut() = lines;
    }

    pub fn remember(&mut self, limit: usize) {
        if limit > 0 && !self.expanded().trim().is_empty() {
            while self.history.len() >= limit {
                self.history.remove(0);
            }
            let mut draft = self.draft();
            draft.message.retain_shown();
            self.history.push(draft);
            if let Some(aged) = self.history.len().checked_sub(PICTURED_HISTORY + 1) {
                self.history[aged].message.pictures.clear();
            }
        }
        self.history_position = None;
    }

    pub fn history_previous(&mut self) -> bool {
        if self.history_position.is_some() && self.row > 0 {
            return false;
        }
        let position = match self.history_position {
            Some(position) => position.saturating_sub(1),
            None if self.lines.len() == 1
                && self.lines[0].is_empty()
                && !self.history.is_empty() =>
            {
                self.history.len() - 1
            }
            None => return false,
        };
        self.load_history(position);
        true
    }

    pub fn history_next(&mut self) -> bool {
        let Some(position) = self.history_position else {
            return false;
        };
        if self.row + 1 < self.lines.len() {
            return false;
        }
        if position + 1 == self.history.len() {
            self.take();
            self.history_position = None;
        } else {
            self.load_history(position + 1);
        }
        true
    }

    fn load_history(&mut self, position: usize) {
        let draft = self.history[position].clone();
        self.set_draft(draft);
        self.history_position = Some(position);
    }

    fn set_draft(&mut self, draft: Draft) {
        self.typing = None;
        *self.lines_mut() = draft.message.lines;
        self.pastes.adopt(draft.pastes);
        self.pictures = draft.message.pictures;
        self.row = self.lines.len() - 1;
        self.col = self.line_len();
        self.undo.clear();
        self.vim.reset();
    }

    /// Fills the history with prompts from an earlier run, oldest first, keeping the newest `limit`.
    /// They come back as plain text, so a prompt that held a paste recalls as its expanded text.
    pub fn seed_history(&mut self, prompts: Vec<String>, limit: usize) {
        let skip = prompts.len().saturating_sub(limit);
        self.history = prompts
            .into_iter()
            .skip(skip)
            .map(|prompt| Draft {
                message: Message::from_images(&prompt, Vec::new()),
                pastes: Pastes::new(),
            })
            .collect();
    }

    /// Every distinct history text, newest first, with the index `recall` takes. A text that was
    /// sent more than once is listed once, at its newest place.
    pub fn history_rows(&self) -> Vec<(usize, String)> {
        let mut seen = HashSet::new();
        self.history
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, draft)| {
                let text = draft.pastes.expand(&draft.message.text());
                seen.insert(text.clone()).then_some((index, text))
            })
            .collect()
    }

    fn message(&self) -> Message {
        Message {
            lines: self.lines.clone(),
            pictures: self.pictures.clone(),
        }
    }

    fn draft(&self) -> Draft {
        Draft {
            message: self.message(),
            pastes: self.pastes.clone(),
        }
    }

    /// Sets the draft aside and leaves the input empty, for the history search to use as its query.
    pub fn park(&mut self) {
        let draft = self.draft();
        self.take();
        self.parked = Some(draft);
    }

    /// Parks an empty draft beneath the live box, which is a query, unless a draft is parked already.
    pub(crate) fn park_beneath(&mut self) {
        self.parked.get_or_insert_with(|| Draft {
            message: Message::from_images("", Vec::new()),
            pastes: Pastes::new(),
        });
    }

    /// Sets a `/tree` prompt's box aside and leaves the input empty. The parked draft stays.
    pub(crate) fn set_aside(&mut self) {
        self.aside = Some(self.lift_box());
        self.park_beneath();
        self.take();
    }

    /// Puts the prompt's box back, when one is aside.
    pub(crate) fn restore_aside(&mut self) {
        if let Some(prompt) = self.aside.take() {
            self.set_box(prompt);
        }
    }

    /// Puts the parked draft back in place of the query. A prompt's box aside is dropped.
    pub fn unpark(&mut self) {
        self.aside = None;
        if let Some(draft) = self.parked.take() {
            self.set_draft(draft);
        }
    }

    /// Makes the parked draft the live box and returns the query. `None` when nothing is parked.
    pub(crate) fn lift_query(&mut self) -> Option<Query> {
        let parked = self.parked.take()?;
        let query = self.lift_box();
        self.set_draft(parked);
        Some(query)
    }

    /// The live box with its editing state. Its undo history moves out with it.
    fn lift_box(&mut self) -> Query {
        Query {
            text: self.draft(),
            row: self.row,
            col: self.col,
            undo: std::mem::replace(&mut self.undo, UndoStack::new()),
            typing: self.typing,
            yanked: self.yanked,
            view_scroll: self.view_scroll.get(),
            history_position: self.history_position,
            vim: self.vim.clone(),
        }
    }

    /// Parks the live box again and puts back the query `lift_query` returned.
    pub(crate) fn restore_query(&mut self, query: Query) {
        self.park();
        self.set_box(query);
    }

    fn set_box(&mut self, query: Query) {
        self.set_draft(query.text);
        self.row = query.row;
        self.col = query.col;
        self.undo = query.undo;
        self.typing = query.typing;
        self.yanked = query.yanked;
        self.view_scroll.set(query.view_scroll);
        self.history_position = query.history_position;
        self.vim = query.vim;
    }

    /// Puts history entry `index` in a `/tree` prompt's box. The parked draft stays aside.
    pub(crate) fn recall_into_prompt(&mut self, index: usize) {
        let Some(target) = self.history.get(index).cloned() else {
            self.restore_aside();
            return;
        };
        self.aside = None;
        self.set_draft(target);
    }

    /// Puts `messages` back above what is typed, `separator` between the parts, and leaves the
    /// cursor at the end. A blank draft is replaced. `floor` is the highest marker number spoken
    /// for outside the box.
    pub(crate) fn put_back(&mut self, messages: Vec<Message>, separator: &str, floor: usize) {
        let mut draft = self.message();
        let (text, pictures) = composer::stack(messages, &mut draft, separator, floor);
        if text.is_empty() {
            return;
        }
        self.snapshot();
        *self.lines_mut() = draft.lines;
        self.pictures = draft.pictures;
        self.pictures.extend(pictures);
        let blank = self.lines.iter().all(|line| line.trim().is_empty());
        if blank {
            *self.lines_mut() = vec![String::new()];
        }
        self.row = 0;
        self.col = 0;
        self.insert_raw(&text);
        if !blank {
            self.insert_raw(separator);
        }
        self.row = self.lines.len() - 1;
        self.col = self.line_len();
    }

    /// Replaces the text, as an editor returns it, and keeps the pictures whose markers are
    /// still in it.
    pub fn replace_text(&mut self, text: &str) {
        let mut message = self.message();
        message.lines = text.split('\n').map(str::to_owned).collect();
        message.retain_shown();
        self.set_message(message);
    }

    /// Replaces the text and the pictures, with the cursor at the end.
    pub(crate) fn set_message(&mut self, message: Message) {
        self.snapshot();
        *self.lines_mut() = message.lines;
        self.pictures = message.pictures;
        self.row = self.lines.len() - 1;
        self.col = self.line_len();
        self.vim.reset();
    }

    /// Takes the draft as a message: paste markers expanded, dormant pictures dropped. Clears the
    /// box as `take` does.
    pub(crate) fn take_message(&mut self) -> Message {
        let mut message = self.message();
        message.retain_shown();
        message.lines = self.take().split('\n').map(str::to_owned).collect();
        message
    }

    /// Replaces the input with history entry `index`. The parked draft is not lost: it joins the
    /// history as a cleared draft does, so Up finds it again.
    pub fn recall(&mut self, index: usize, limit: usize) {
        let Some(target) = self.history.get(index).cloned() else {
            self.unpark();
            return;
        };
        if let Some(parked) = self.parked.take() {
            self.set_draft(parked);
            self.remember(limit);
        }
        self.set_draft(target);
    }

    pub fn backspace(&mut self) {
        if let Some(marker) = self.marker_before_cursor() {
            self.snapshot();
            self.remove_marker(marker);
        } else if self.col > 0 {
            self.snapshot();
            let range = self.char_range(self.col - 1, self.col);
            let row = self.row;
            self.lines_mut()[row].replace_range(range, "");
            self.col -= 1;
        } else if self.row > 0 {
            self.snapshot();
            let removed = self.row;
            let line = self.lines_mut().remove(removed);
            self.row -= 1;
            self.col = self.line_len();
            let row = self.row;
            self.lines_mut()[row].push_str(&line);
        }
    }

    pub fn delete(&mut self) {
        if let Some(marker) = self.marker_after_cursor() {
            self.snapshot();
            self.remove_marker(marker);
        } else if self.col < self.line_len() {
            self.snapshot();
            let range = self.char_range(self.col, self.col + 1);
            let row = self.row;
            self.lines_mut()[row].replace_range(range, "");
        } else if self.row + 1 < self.lines.len() {
            self.snapshot();
            let row = self.row;
            let next = self.lines_mut().remove(row + 1);
            self.lines_mut()[row].push_str(&next);
        }
    }

    pub fn move_word_left(&mut self) {
        self.typing = None;
        if self.col > 0 {
            self.col = word_target(
                &self.lines[self.row],
                self.col,
                &self.pastes,
                Direction::Back,
            );
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line_len();
        }
    }

    pub fn move_word_right(&mut self) {
        self.typing = None;
        if self.col < self.line_len() {
            self.col = word_target(
                &self.lines[self.row],
                self.col,
                &self.pastes,
                Direction::Forward,
            );
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    /// Deletes back to the word start (a paste marker counts as one word); at col 0 joins up.
    pub fn delete_word_backward(&mut self) {
        if self.col == 0 {
            if self.row > 0 {
                self.snapshot();
                let removed = self.row;
                let line = self.lines_mut().remove(removed);
                self.row -= 1;
                self.col = self.line_len();
                let row = self.row;
                self.lines_mut()[row].push_str(&line);
                self.kill.push("\n", true, false);
            }
        } else {
            let from = word_target(
                &self.lines[self.row],
                self.col,
                &self.pastes,
                Direction::Back,
            );
            self.kill_range(from, self.col, true);
        }
    }

    /// Deletes forward to the word end; at line end joins the line below.
    pub fn delete_word_forward(&mut self) {
        if self.col < self.line_len() {
            let to = word_target(
                &self.lines[self.row],
                self.col,
                &self.pastes,
                Direction::Forward,
            );
            self.kill_range(self.col, to, false);
        } else if self.row + 1 < self.lines.len() {
            self.snapshot();
            let row = self.row;
            let next = self.lines_mut().remove(row + 1);
            self.lines_mut()[row].push_str(&next);
            self.kill.push("\n", false, false);
        }
    }

    /// Deletes chars `from..to` on this line and kills them (prepended if `prepend`).
    fn kill_range(&mut self, from: usize, to: usize, prepend: bool) {
        if from == to {
            return;
        }
        self.snapshot();
        let range = self.char_range(from, to);
        let killed = self.pastes.expand(&self.lines[self.row][range.clone()]);
        let row = self.row;
        self.lines_mut()[row].replace_range(range, "");
        self.col = from;
        self.kill.push(&killed, prepend, false);
    }

    pub fn move_left(&mut self) {
        self.typing = None;
        if let Some(marker) = self.marker_before_cursor() {
            self.col = marker.start;
        } else if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line_len();
        }
    }

    pub fn move_right(&mut self) {
        self.typing = None;
        if let Some(marker) = self.marker_after_cursor() {
            self.col = marker.end;
        } else if self.col < self.line_len() {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_up(&mut self) {
        self.typing = None;
        if self.row > 0 {
            self.row -= 1;
            self.land_on_row();
        }
    }

    pub fn move_down(&mut self) {
        self.typing = None;
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.land_on_row();
        }
    }

    pub fn move_home(&mut self) {
        self.typing = None;
        self.col = 0;
    }

    pub fn move_end(&mut self) {
        self.typing = None;
        self.col = self.line_len();
    }

    /// Kill from cursor to end of line; at end, kill the joining newline.
    pub fn kill_to_end(&mut self) {
        if self.col < self.line_len() {
            self.snapshot();
            let start = byte_index(&self.lines[self.row], self.col);
            let row = self.row;
            let killed = self.lines_mut()[row].split_off(start);
            let text = self.pastes.expand(&killed);
            self.kill.push(&text, false, false);
        } else if self.row + 1 < self.lines.len() {
            self.snapshot();
            let row = self.row;
            let next = self.lines_mut().remove(row + 1);
            self.lines_mut()[row].push_str(&next);
            self.kill.push("\n", false, false);
        }
    }

    /// Insert the newest killed text at the cursor.
    pub fn yank(&mut self) {
        let Some(text) = self.kill.peek().map(str::to_string) else {
            return;
        };
        self.snapshot();
        self.insert_raw(&text);
        self.yanked = Some((self.row, self.col));
    }

    /// Right after a yank, swaps in the next older kill; elsewhere a no-op (pi's editor).
    pub fn yank_pop(&mut self) {
        if self.kill.len() < 2 || self.yanked != Some((self.row, self.col)) {
            return;
        }
        self.undo();
        self.kill.rotate();
        self.yank();
    }

    /// Kills text before the cursor; at col 0 joins (and kills) the newline above.
    pub fn kill_to_start(&mut self) {
        if self.col > 0 {
            self.kill_range(0, self.col, true);
        } else {
            self.delete_word_backward();
        }
    }

    pub fn undo(&mut self) {
        self.typing = None;
        if let Some(state) = self.undo.pop() {
            *self.lines_mut() = state.message.lines;
            self.pictures = state.message.pictures; // undone pastes send no picture
            self.row = state.row;
            self.col = state.col;
        }
    }

    /// The text as one string, lines joined by '\n'. Clears the buffer and its undo history;
    /// the kill ring survives; the next draft starts in Insert mode.
    pub fn take(&mut self) -> String {
        let text = self.expanded();
        self.typing = None;
        *self.lines_mut() = vec![String::new()];
        self.row = 0;
        self.col = 0;
        self.undo.clear();
        self.view_scroll.set(0);
        self.pastes.clear();
        self.pictures.clear();
        self.vim.reset();
        text
    }

    /// Moves the caret to a byte column on `row` without changing the text. Ends the typing group and clears
    /// `yanked`, as the caret moves do.
    pub fn move_caret(&mut self, row: usize, byte_col: usize) {
        self.typing = None;
        self.yanked = None;
        self.row = row;
        self.col = char_len(&self.lines[row][..byte_col]);
    }

    /// Replaces the text with a completed buffer, cursor at a byte column on `row`.
    pub fn replace(&mut self, lines: Vec<String>, row: usize, byte_col: usize) {
        self.snapshot();
        self.col = char_len(&lines[row][..byte_col]);
        self.row = row;
        *self.lines_mut() = lines;
    }

    fn snapshot(&mut self) {
        self.history_position = None;
        self.yanked = None;
        self.typing = None;
        self.undo.push(Snapshot {
            message: self.message(),
            row: self.row,
            col: self.col,
        });
    }

    /// Marker range the cursor sits in or just after (backspace/move_left).
    fn marker_before_cursor(&self) -> Option<Range<usize>> {
        self.marker_where(|marker, col| marker.start < col && col <= marker.end)
    }

    /// Marker range the cursor sits in or just before (delete/move_right).
    fn marker_after_cursor(&self) -> Option<Range<usize>> {
        self.marker_where(|marker, col| marker.start <= col && col < marker.end)
    }

    fn marker_where(&self, touches: impl Fn(&Range<usize>, usize) -> bool) -> Option<Range<usize>> {
        let line = &self.lines[self.row];
        self.pastes
            .spans(line)
            .into_iter()
            .map(|span| char_len(&line[..span.start])..char_len(&line[..span.end]))
            .find(|marker| touches(marker, self.col))
    }

    /// Removes a marker's chars and leaves the cursor where the marker began.
    fn remove_marker(&mut self, marker: Range<usize>) {
        let range = self.char_range(marker.start, marker.end);
        let row = self.row;
        self.lines_mut()[row].replace_range(range, "");
        self.col = marker.start;
    }

    /// Clamps the column to the row the cursor moved onto, then moves it to a marker's start when
    /// it would land strictly inside one.
    fn land_on_row(&mut self) {
        self.col = self.col.min(self.line_len());
        if let Some(marker) =
            self.marker_where(|marker, col| marker.start < col && col < marker.end)
        {
            self.col = marker.start;
        }
    }

    /// Insert `text` at the cursor, splitting the line at each '\n'.
    fn insert_raw(&mut self, text: &str) {
        let parts: Vec<&str> = text.split('\n').collect();
        let (row, col) = (self.row, self.col);
        let at = self.cursor_byte_at(row, col);
        self.edits += 1;
        if parts.len() == 1 {
            self.lines[row].insert_str(at, text);
            self.col = col + char_len(text);
            self.cursor_byte.set(Some((row, self.col, at + text.len())));
            if let Some(count) = self.at_count.get() {
                self.at_count.set(Some(count + text.matches('@').count()));
            }
            return;
        }
        self.cursor_byte.set(None);
        self.at_count.set(None);
        let line = &mut self.lines[row];
        let tail = line.split_off(at);
        line.push_str(parts[0]);
        let last = parts[parts.len() - 1];
        let mut inserted: Vec<String> = parts[1..parts.len() - 1]
            .iter()
            .map(|part| part.to_string())
            .collect();
        inserted.push(format!("{last}{tail}"));
        self.lines.splice(row + 1..row + 1, inserted);
        self.row = row + parts.len() - 1;
        self.col = char_len(last);
    }

    fn line_len(&self) -> usize {
        char_len(&self.lines[self.row])
    }

    fn char_range(&self, from: usize, to: usize) -> Range<usize> {
        let line = &self.lines[self.row];
        byte_index(line, from)..byte_index(line, to)
    }
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// Byte offset of character `index`; the line's length when `index` is past its end.
fn byte_index(text: &str, index: usize) -> usize {
    text.char_indices()
        .nth(index)
        .map_or(text.len(), |(byte, _)| byte)
}

#[derive(Clone, Copy)]
enum Direction {
    Back,
    Forward,
}

/// The char column a word move or word deletion from `col` reaches: the start of the word before
/// it, or the end of the word after it.
fn word_target(line: &str, col: usize, pastes: &Pastes, direction: Direction) -> usize {
    let segment: &dyn for<'t> Fn(&'t str) -> Vec<WordSegment<'t>> =
        &|text| segments_with_markers(text, pastes);
    let atomic = |text: &str| is_marker(pastes, text);
    let navigation = WordNavigation {
        segment: Some(&segment),
        is_atomic_segment: Some(&atomic),
    };
    let cursor = byte_index(line, col);
    let target = match direction {
        Direction::Back => find_word_backward(line, cursor, &navigation),
        Direction::Forward => find_word_forward(line, cursor, &navigation),
    };
    char_len(&line[..target])
}

/// `word_segments` with each live paste marker merged into one segment, as pi's `segmentWithMarkers`
/// does, so a marker is one word for movement and deletion.
fn segments_with_markers<'a>(text: &'a str, pastes: &Pastes) -> Vec<WordSegment<'a>> {
    let spans = pastes.spans(text);
    word_segments(text)
        .into_iter()
        .filter_map(
            |segment| match spans.iter().find(|span| span.contains(&segment.start)) {
                None => Some(segment),
                Some(span) if segment.start == span.start => Some(WordSegment {
                    start: span.start,
                    segment: &text[span.clone()],
                    word_like: false,
                }),
                Some(_) => None,
            },
        )
        .collect()
}

fn is_marker(pastes: &Pastes, text: &str) -> bool {
    matches!(pastes.spans(text).as_slice(), [span] if span.start == 0 && span.end == text.len())
}

/// A line that is only `$` opens `$EDITOR` on the draft.
pub fn opens_editor(line: &str) -> bool {
    line.trim() == "$"
}

static EDIT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Runs the external editor on `initial` through a staged copy; command is `configured`
/// (`chat.externalEditor`), then `$EDITOR`, `$VISUAL`, `vi`.
pub fn edit_draft(initial: &str, configured: &str, stdin: Stdio) -> Result<String, String> {
    let mut spec = configured.trim();
    let mut env_val = String::new();
    if spec.is_empty() {
        for var in ["EDITOR", "VISUAL"] {
            if let Ok(val) = std::env::var(var)
                && !val.trim().is_empty()
            {
                env_val = val;
                break;
            }
        }
        spec = if env_val.trim().is_empty() {
            "vi"
        } else {
            env_val.trim()
        };
    }
    let seed = format!(
        "{}_{}",
        frank_types::since_epoch(SystemTime::now()).map_or(0, |span| span.subsec_nanos()),
        EDIT_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    edit_draft_with(initial, spec, &seed, stdin)
}

/// Runs `editor` on a staged copy of `initial`. The spec splits on whitespace, so `code --wait`
/// launches `code --wait <path>`.
fn edit_draft_with(
    initial: &str,
    editor: &str,
    seed: &str,
    stdin: Stdio,
) -> Result<String, String> {
    let mut path = staging_path(seed, 0);
    let mut attempt = 0;
    loop {
        match stage_draft(&path, initial) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 7 => {
                attempt += 1;
                path = staging_path(seed, attempt);
            }
            Err(e) => return Err(format!("edit failed: cannot stage draft: {e}")),
        }
    }
    let mut words = editor.split_whitespace();
    let program = words.next().unwrap_or("vi");
    let launched = Command::new(program)
        .args(words)
        .arg(&path)
        .stdin(stdin)
        .status();
    let status = launched.map_err(|e| {
        let _ = std::fs::remove_file(&path);
        format!("edit failed: cannot launch {program:?}: {e}")
    })?;
    if !status.success() {
        let _ = std::fs::remove_file(&path);
        return Err(format!("edit aborted: {program} exited {status}"));
    }
    let body = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    let body = body.map_err(|e| format!("edit failed: cannot read back draft: {e}"))?;
    if body.trim().is_empty() {
        return Err("edit aborted: empty draft".to_string());
    }
    Ok(body.trim_end().to_string())
}

/// The staging file for one attempt. `attempt` 0 is the first choice; a later one is taken when
/// that name is already there.
fn staging_path(seed: &str, attempt: u8) -> std::path::PathBuf {
    let pid = std::process::id();
    let name = if attempt == 0 {
        format!("frank_edit_{pid}_{seed}.md")
    } else {
        format!("frank_edit_{pid}_{seed}_{attempt}.md")
    };
    std::env::temp_dir().join(name)
}

/// Writes the draft to a fresh staging file that only the owner can read.
fn stage_draft(path: &Path, initial: &str) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(initial.as_bytes())
    }
    #[cfg(not(unix))]
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        std::io::Write::write_all(&mut file, initial.as_bytes())
    }
}

