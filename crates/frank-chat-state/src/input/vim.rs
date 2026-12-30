//! The chat input's vim commands. The state machine in `frank_tui_chat::chat::vim` decides what a key
//! means; this applies what it returns to the buffer, its kill ring, its pastes and its undo. The
//! vim register is the kill ring, so a `y` and a `ctrl+y` read the same newest entry.

use super::{InputBuffer, byte_index, char_len};
use frank_tui_chat::chat::vim::{VimBuffer, VimCommand, VimKey, VimMode, VimPosition, VimView};

impl InputBuffer {
    /// Routes one key through the vim state machine. `false` leaves the key to the chat: mode is
    /// Insert, or a quiet Normal mode's Escape, which is still the interrupt.
    pub fn vim_key(&mut self, key: VimKey) -> bool {
        let cursor = VimPosition {
            line: self.row,
            col: self.col,
        };
        let commands = self.vim.handle_key(
            key,
            &VimBuffer {
                lines: &self.lines,
                cursor,
            },
        );
        let Some(commands) = commands else {
            return false;
        };
        self.apply_vim(commands);
        true
    }

    /// The mode the input box draws and the terminal's cursor shape follows.
    pub fn vim_view(&self) -> VimView {
        let cursor = VimPosition {
            line: self.row,
            col: self.col,
        };
        VimView {
            mode: self.vim.mode(),
            pending: self.vim.pending_text(),
            selection: self.vim.selection(cursor),
        }
    }

    fn apply_vim(&mut self, commands: Vec<VimCommand>) {
        for command in commands {
            match command {
                VimCommand::Move(to) => self.vim_move(to),
                VimCommand::Yank { from, to, linewise } => self.vim_yank(from, to, linewise),
                VimCommand::Delete { from, to, linewise } => self.vim_delete(from, to, linewise),
                VimCommand::OpenLine { below } => self.vim_open_line(below),
                VimCommand::Paste { after } => self.vim_paste(after),
                VimCommand::Undo => self.undo(),
                VimCommand::ToggleCase { from, to } => self.vim_toggle_case(from, to),
            }
        }
        if self.vim.mode() != VimMode::Insert {
            self.col = self.col.min(self.line_len().saturating_sub(1));
        }
    }

    /// `~`: swaps the case of the characters from `from` to `to` on one line. A paste marker is
    /// not text the user typed, so its characters are left alone.
    fn vim_toggle_case(&mut self, from: VimPosition, to: VimPosition) {
        let line = &self.lines[from.line];
        let markers = self.pastes.spans(line);
        let mut toggled = String::with_capacity(line.len());
        for (col, (byte, c)) in line.char_indices().enumerate() {
            let typed = !markers.iter().any(|m| m.start <= byte && byte < m.end);
            if typed && (from.col..to.col).contains(&col) {
                if c.is_lowercase() {
                    toggled.extend(c.to_uppercase());
                } else {
                    toggled.extend(c.to_lowercase());
                }
            } else {
                toggled.push(c);
            }
        }
        if toggled != *line {
            self.snapshot();
            self.lines_mut()[from.line] = toggled;
        }
    }

    fn vim_move(&mut self, to: VimPosition) {
        self.typing = None;
        self.row = to.line.min(self.lines.len() - 1);
        self.col = to.col;
        self.land_on_row();
    }

    fn vim_yank(&mut self, from: VimPosition, to: VimPosition, linewise: bool) {
        let text = self.vim_slice(from, to, linewise);
        if linewise {
            self.kill.push(&format!("{text}\n"), false, false);
        } else {
            self.kill.push(&text, false, false);
        }
    }

    fn vim_delete(&mut self, from: VimPosition, to: VimPosition, linewise: bool) {
        if linewise {
            let last = to.line.min(self.lines.len() - 1);
            let text = self.vim_slice(from, to, true);
            self.snapshot();
            self.kill.push(&format!("{text}\n"), false, false);
            self.lines_mut().drain(from.line..=last);
            if self.lines.is_empty() {
                self.lines_mut().push(String::new());
            }
            self.row = from.line.min(self.lines.len() - 1);
            self.col = 0;
            return;
        }
        let (from, to) = self.vim_widen(from, to);
        if from == to {
            return;
        }
        let text = self.vim_slice(from, to, false);
        self.snapshot();
        self.kill.push(&text, false, false);
        self.vim_remove(from, to);
        self.row = from.line;
        self.col = from.col;
    }

    /// The text between two positions, `to` exclusive. A linewise span is the whole of each line it
    /// covers, joined by a newline. A paste marker reads as the text it stands for.
    fn vim_slice(&self, from: VimPosition, to: VimPosition, linewise: bool) -> String {
        let (from, to) = self.vim_widen(from, to);
        let text = if linewise {
            let last = to.line.min(self.lines.len() - 1);
            self.lines[from.line..=last].join("\n")
        } else if from.line == to.line {
            let line = &self.lines[from.line];
            line[byte_index(line, from.col)..byte_index(line, to.col)].to_string()
        } else {
            let head = &self.lines[from.line];
            let tail = &self.lines[to.line];
            let mut parts = vec![head[byte_index(head, from.col)..].to_string()];
            parts.extend(self.lines[from.line + 1..to.line].iter().cloned());
            parts.push(tail[..byte_index(tail, to.col)].to_string());
            parts.join("\n")
        };
        self.pastes.expand(&text)
    }

    /// Removes the text between two positions, `to` exclusive, joining the lines it spans.
    fn vim_remove(&mut self, from: VimPosition, to: VimPosition) {
        if from.line == to.line {
            let line = &self.lines[from.line];
            let range = byte_index(line, from.col)..byte_index(line, to.col);
            self.lines_mut()[from.line].replace_range(range, "");
            return;
        }
        let head = &self.lines[from.line];
        let tail = &self.lines[to.line];
        let joined = format!(
            "{}{}",
            &head[..byte_index(head, from.col)],
            &tail[byte_index(tail, to.col)..]
        );
        self.lines_mut().splice(from.line..=to.line, [joined]);
    }

    fn vim_open_line(&mut self, below: bool) {
        self.snapshot();
        let at = if below { self.row + 1 } else { self.row };
        self.lines_mut().insert(at, String::new());
        self.row = at;
        self.col = 0;
    }

    fn vim_paste(&mut self, after: bool) {
        let Some(text) = self.kill.peek().map(str::to_string) else {
            return;
        };
        self.snapshot();
        let Some(body) = text.strip_suffix('\n') else {
            if after && self.col < self.line_len() {
                self.col += 1;
            }
            self.insert_raw(&text);
            return;
        };
        let at = if after { self.row + 1 } else { self.row };
        self.lines_mut()
            .splice(at..at, body.split('\n').map(str::to_string));
        self.row = at;
        self.col = 0;
    }

    /// The span widened so it never cuts a paste marker in half: an end that lands inside a marker
    /// moves to that marker's start or end, so the selection takes the whole placeholder.
    fn vim_widen(&self, from: VimPosition, to: VimPosition) -> (VimPosition, VimPosition) {
        let start = self.vim_snap(from, true);
        let end = self.vim_snap(to, false);
        if start <= end {
            (start, end)
        } else {
            (end, start)
        }
    }

    fn vim_snap(&self, pos: VimPosition, to_start: bool) -> VimPosition {
        let line = &self.lines[pos.line];
        let inside = self
            .pastes
            .spans(line)
            .into_iter()
            .map(|span| char_len(&line[..span.start])..char_len(&line[..span.end]))
            .find(|marker| marker.start < pos.col && pos.col < marker.end);
        match inside {
            Some(marker) => VimPosition {
                line: pos.line,
                col: if to_start { marker.start } else { marker.end },
            },
            None => pos,
        }
    }
}
