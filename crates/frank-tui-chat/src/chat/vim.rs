//! Modal editing for the chat input: a pure state machine. It reads the draft's lines and cursor
//! and returns the edits to apply, so every motion and operator is testable without a terminal and
//! the buffer keeps its own undo, kill ring and paste markers.
//!
//! A usable subset of Vim, not a reimplementation: the modes, motions and operators that
//! `docs/usage.md` lists. Ported from a reference terminal UI's Vim module at a pinned revision, cut to that
//! subset and reshaped onto character columns.

use frank_tui::terminal::CursorShape;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A position in the input: which line, and which character column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct VimPosition {
    pub line: usize,
    pub col: usize,
}

/// The editing mode the input box shows and the terminal's cursor shape follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimMode {
    Insert,
    Normal,
    Visual,
}

impl VimMode {
    /// The word the input box draws beside its title.
    pub fn label(self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Normal => "NORMAL",
            Self::Visual => "VISUAL",
        }
    }

    /// The terminal cursor shape this mode wants: a bar while the input takes text, a block while
    /// vim holds it in Normal or Visual.
    pub fn cursor_shape(self) -> CursorShape {
        match self {
            Self::Insert => CursorShape::Bar,
            Self::Normal | Self::Visual => CursorShape::Block,
        }
    }
}

/// What the input box draws for vim: the mode beside its title, a half-typed command, and the
/// Visual selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VimView {
    pub mode: VimMode,
    /// The count and operator waiting for a motion, `2d` after `2` then `d`; empty when none.
    pub pending: String,
    /// The selected characters, both ends included.
    pub selection: Option<(VimPosition, VimPosition)>,
}

impl VimView {
    /// The mode word, then the half-typed command when there is one: `NORMAL`, `NORMAL 2d`.
    pub fn label(&self) -> String {
        if self.pending.is_empty() {
            self.mode.label().to_owned()
        } else {
            format!("{} {}", self.mode.label(), self.pending)
        }
    }
}

/// One key press the state machine reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimKey {
    Escape,
    Char(char),
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
}

impl VimKey {
    /// The key press as vim reads it, or `None` for a key it never binds: a control or alt chord,
    /// Enter, Tab, and the named keys outside the four arrows and Home and End.
    pub fn of(event: &KeyEvent) -> Option<Self> {
        match event.code {
            KeyCode::Esc => Some(Self::Escape),
            KeyCode::Up => Some(Self::Up),
            KeyCode::Down => Some(Self::Down),
            KeyCode::Left => Some(Self::Left),
            KeyCode::Right => Some(Self::Right),
            KeyCode::Home => Some(Self::Home),
            KeyCode::End => Some(Self::End),
            KeyCode::Char(c)
                if !event.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                Some(Self::Char(c))
            }
            _ => None,
        }
    }
}

/// One edit the buffer applies. Positions are character positions and `to` is exclusive, so a range
/// is the same whichever motion made it, and a linewise range covers `from.line` through `to.line`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimCommand {
    Move(VimPosition),
    Yank {
        from: VimPosition,
        to: VimPosition,
        linewise: bool,
    },
    Delete {
        from: VimPosition,
        to: VimPosition,
        linewise: bool,
    },
    OpenLine {
        below: bool,
    },
    Paste {
        after: bool,
    },
    Undo,
    /// `~`: swap the case of the characters in the range.
    ToggleCase {
        from: VimPosition,
        to: VimPosition,
    },
}

/// The draft as the state machine reads it.
#[derive(Debug, Clone, Copy)]
pub struct VimBuffer<'a> {
    pub lines: &'a [String],
    pub cursor: VimPosition,
}

impl VimBuffer<'_> {
    fn line(&self, index: usize) -> &str {
        self.lines.get(index).map_or("", String::as_str)
    }

    /// Characters on a line. A row past the last line has none.
    fn len(&self, index: usize) -> usize {
        self.line(index).chars().count()
    }
}

/// What a motion reached, and how an operator over it behaves.
#[derive(Debug, Clone, Copy)]
struct Motion {
    to: VimPosition,
    /// The character under `to` is part of the motion, as it is for `e` and `$`.
    inclusive: bool,
    /// The motion spans whole lines, as `j` and `k` do.
    linewise: bool,
}

/// The column `j` and `k` aim for.
#[derive(Debug, Clone, Copy)]
enum Desired {
    Column(usize),
    /// `$`, which keeps the next `j` on the end of its line whatever that line's length.
    End,
}

/// The vim state of one draft.
#[derive(Debug, Clone)]
pub struct VimState {
    mode: VimMode,
    /// The fixed end of a Visual selection; the cursor is the moving end.
    anchor: Option<VimPosition>,
    /// The digits typed so far, `None` when no count is being typed.
    count: Option<usize>,
    /// The count typed before the waiting operator. Digits after it start a count of their own,
    /// and the two multiply.
    operator_count: Option<usize>,
    /// The operator waiting for a motion: `d`, `y` or `c`.
    operator: Option<char>,
    desired: Option<Desired>,
}

impl Default for VimState {
    fn default() -> Self {
        Self::new()
    }
}

impl VimState {
    pub fn new() -> Self {
        Self {
            mode: VimMode::Insert,
            anchor: None,
            count: None,
            operator_count: None,
            operator: None,
            desired: None,
        }
    }

    pub fn mode(&self) -> VimMode {
        self.mode
    }

    /// The count and operator typed so far, as the title shows them: `2d`, `3`, `y`. Counts on
    /// both sides of the operator show as their product, `6d` for `2d3`.
    pub fn pending_text(&self) -> String {
        let count = self.typed_count().map(|count| count.to_string());
        let operator = self.operator.map(String::from);
        count.into_iter().chain(operator).collect()
    }

    /// Whether half a command is typed, which Escape cancels before anything else.
    pub fn pending(&self) -> bool {
        self.count.is_some() || self.operator.is_some()
    }

    /// The Visual selection as ordered, inclusive positions.
    pub fn selection(&self, cursor: VimPosition) -> Option<(VimPosition, VimPosition)> {
        let anchor = self.anchor.filter(|_| self.mode == VimMode::Visual)?;
        Some(if anchor <= cursor {
            (anchor, cursor)
        } else {
            (cursor, anchor)
        })
    }

    /// Back to a quiet Insert mode. A sent or recalled draft starts as a fresh insert.
    pub fn reset(&mut self) {
        self.mode = VimMode::Insert;
        self.anchor = None;
        self.desired = None;
        self.clear_pending();
    }

    /// Reads one key against `buf`. `Some` holds the edits to apply, empty when the key only moved
    /// the state; `None` leaves the key to the chat, which is vim off, a key it never binds, or a
    /// quiet Normal mode's Escape, the chat's interrupt.
    pub fn handle_key(&mut self, key: VimKey, buf: &VimBuffer<'_>) -> Option<Vec<VimCommand>> {
        if key == VimKey::Escape {
            return self.escape(buf);
        }
        if self.mode == VimMode::Insert {
            return None;
        }
        let ch = match key {
            VimKey::Up => 'k',
            VimKey::Down => 'j',
            VimKey::Left => 'h',
            VimKey::Right => 'l',
            VimKey::Home => '0',
            VimKey::End => '$',
            VimKey::Char(c) => c,
            VimKey::Escape => return None,
        };
        // A count starts on 1-9; a `0` extends one already being typed and is otherwise line start.
        // Home is line start only, so it is never a digit.
        if let Some(digit) = ch
            .to_digit(10)
            .filter(|digit| key != VimKey::Home && (*digit > 0 || self.count.is_some()))
        {
            let typed = self.count.unwrap_or(0);
            self.count = Some(typed.saturating_mul(10).saturating_add(digit as usize));
            return Some(Vec::new());
        }
        if ch != 'j' && ch != 'k' {
            self.desired = None;
        }
        if let Some(motion) = self.motion(ch, buf) {
            return Some(self.apply_motion(buf, motion));
        }
        Some(if self.mode == VimMode::Visual {
            self.visual_key(ch, buf)
        } else {
            self.normal_key(ch, buf)
        })
    }

    fn escape(&mut self, buf: &VimBuffer<'_>) -> Option<Vec<VimCommand>> {
        if self.pending() {
            self.clear_pending();
            return Some(Vec::new());
        }
        match self.mode {
            VimMode::Normal => None,
            VimMode::Insert => {
                self.mode = VimMode::Normal;
                let back = VimPosition {
                    line: buf.cursor.line,
                    col: buf.cursor.col.saturating_sub(1),
                };
                Some(vec![VimCommand::Move(clamp_normal(buf, back))])
            }
            VimMode::Visual => {
                self.mode = VimMode::Normal;
                self.anchor = None;
                Some(vec![VimCommand::Move(clamp_normal(buf, buf.cursor))])
            }
        }
    }

    fn clear_pending(&mut self) {
        self.count = None;
        self.operator_count = None;
        self.operator = None;
    }

    /// The count typed before the operator times the one typed after it, `None` when neither was.
    fn typed_count(&self) -> Option<usize> {
        match (self.operator_count, self.count) {
            (Some(before), Some(after)) => Some(before.saturating_mul(after)),
            (before, after) => before.or(after),
        }
    }

    /// The count typed so far, one when none. An operator still needs it, so it is not cleared.
    fn count(&self) -> usize {
        self.typed_count().unwrap_or(1)
    }

    fn take_count(&mut self) -> usize {
        let count = self.count();
        self.count = None;
        self.operator_count = None;
        count
    }

    /// The motion a Normal or Visual key asks for, with the count already applied.
    fn motion(&mut self, ch: char, buf: &VimBuffer<'_>) -> Option<Motion> {
        let count = self.count();
        let row = buf.cursor.line;
        let col = buf.cursor.col;
        let at = |col: usize| VimPosition { line: row, col };
        match ch {
            'h' => Some(Motion {
                to: at(col.saturating_sub(count)),
                inclusive: false,
                linewise: false,
            }),
            'l' => Some(Motion {
                to: at(col.saturating_add(count).min(buf.len(row))),
                inclusive: false,
                linewise: false,
            }),
            'j' | 'k' => {
                let last = buf.lines.len().saturating_sub(1);
                let to = if ch == 'j' {
                    row.saturating_add(count).min(last)
                } else {
                    row.saturating_sub(count)
                };
                let wanted = *self.desired.get_or_insert(Desired::Column(col));
                let col = match wanted {
                    Desired::End => buf.len(to),
                    Desired::Column(col) => col,
                };
                Some(Motion {
                    to: VimPosition { line: to, col },
                    inclusive: false,
                    linewise: true,
                })
            }
            '0' => Some(Motion {
                to: at(0),
                inclusive: false,
                linewise: false,
            }),
            '$' => {
                self.desired = Some(Desired::End);
                Some(Motion {
                    to: at(buf.len(row)),
                    inclusive: true,
                    linewise: false,
                })
            }
            'w' | 'b' | 'e' => {
                let line: Vec<char> = buf.line(row).chars().collect();
                let mut to = col;
                // Vim's `cw` quirk: standing on a non-blank, it changes to the end of the word
                // rather than swallowing the whitespace that follows it.
                if ch == 'w'
                    && self.operator == Some('c')
                    && !line.get(col).is_some_and(|c| c.is_whitespace())
                {
                    for _ in 0..count {
                        let next = word_end(&line, to);
                        if next == to {
                            break;
                        }
                        to = next;
                    }
                    return Some(Motion {
                        to: at(to),
                        inclusive: true,
                        linewise: false,
                    });
                }
                // A motion that stops moving has reached the line's edge, however much count is
                // left, and a count can be as large as `usize::MAX`.
                for _ in 0..count {
                    let next = match ch {
                        'w' => word_right(&line, to),
                        'b' => word_left(&line, to),
                        _ => word_end(&line, to),
                    };
                    if next == to {
                        break;
                    }
                    to = next;
                }
                Some(Motion {
                    to: at(to),
                    inclusive: ch == 'e',
                    linewise: false,
                })
            }
            _ => None,
        }
    }

    /// A bare motion moves the cursor; under an operator it becomes the operated range.
    fn apply_motion(&mut self, buf: &VimBuffer<'_>, motion: Motion) -> Vec<VimCommand> {
        let operator = self.operator.take();
        self.take_count();
        let Some(operator) = operator else {
            let to = if self.mode == VimMode::Visual {
                VimPosition {
                    line: motion.to.line,
                    col: motion.to.col.min(buf.len(motion.to.line)),
                }
            } else {
                clamp_normal(buf, motion.to)
            };
            return vec![VimCommand::Move(to)];
        };
        let from = buf.cursor;
        let (start, mut end) = if motion.to < from {
            (motion.to, from)
        } else {
            (from, motion.to)
        };
        if motion.inclusive {
            end.col = end.col.saturating_add(1).min(buf.len(end.line));
        }
        self.operate(operator, start, end, motion.linewise)
    }

    /// The commands an operator over `start..end` runs, and the mode it leaves behind.
    fn operate(
        &mut self,
        operator: char,
        start: VimPosition,
        end: VimPosition,
        linewise: bool,
    ) -> Vec<VimCommand> {
        match operator {
            'y' => vec![
                VimCommand::Yank {
                    from: start,
                    to: end,
                    linewise,
                },
                VimCommand::Move(start),
            ],
            'c' => {
                self.mode = VimMode::Insert;
                vec![
                    VimCommand::Move(start),
                    VimCommand::Delete {
                        from: start,
                        to: end,
                        linewise: false,
                    },
                ]
            }
            _ => vec![VimCommand::Delete {
                from: start,
                to: end,
                linewise,
            }],
        }
    }

    /// `D`, `C` and `s`: an operator run over one motion without waiting for the motion key.
    fn operate_motion(
        &mut self,
        operator: char,
        motion_key: char,
        buf: &VimBuffer<'_>,
    ) -> Vec<VimCommand> {
        self.operator = Some(operator);
        match self.motion(motion_key, buf) {
            Some(motion) => self.apply_motion(buf, motion),
            None => Vec::new(),
        }
    }

    fn normal_key(&mut self, ch: char, buf: &VimBuffer<'_>) -> Vec<VimCommand> {
        let row = buf.cursor.line;
        let col = buf.cursor.col;
        let at = |col: usize| VimPosition { line: row, col };
        // Motions were taken before this, so a waiting operator accepts only its own key, as in
        // `dd`. Any other key cancels it and does nothing else.
        if self.operator.is_some() && self.operator != Some(ch) {
            self.clear_pending();
            return Vec::new();
        }
        match ch {
            'i' => {
                self.take_count();
                self.mode = VimMode::Insert;
                vec![VimCommand::Move(at(col))]
            }
            'a' => {
                self.take_count();
                self.mode = VimMode::Insert;
                vec![VimCommand::Move(at((col + 1).min(buf.len(row))))]
            }
            'I' => {
                self.take_count();
                self.mode = VimMode::Insert;
                vec![VimCommand::Move(at(first_non_blank(buf.line(row))))]
            }
            'A' => {
                self.take_count();
                self.mode = VimMode::Insert;
                vec![VimCommand::Move(at(buf.len(row)))]
            }
            'o' | 'O' => {
                self.take_count();
                self.mode = VimMode::Insert;
                vec![VimCommand::OpenLine { below: ch == 'o' }]
            }
            'v' => {
                self.take_count();
                self.mode = VimMode::Visual;
                self.anchor = Some(at(col));
                Vec::new()
            }
            'x' => {
                let count = self.take_count();
                let to = col.saturating_add(count).min(buf.len(row));
                if to == col {
                    return Vec::new();
                }
                vec![VimCommand::Delete {
                    from: at(col),
                    to: at(to),
                    linewise: false,
                }]
            }
            'd' | 'y' | 'c' => {
                if self.operator == Some(ch) {
                    let count = self.take_count();
                    self.operator = None;
                    let last = row
                        .saturating_add(count - 1)
                        .min(buf.lines.len().saturating_sub(1));
                    let end = VimPosition {
                        line: last,
                        col: buf.len(last),
                    };
                    return self.operate(ch, at(0), end, true);
                }
                self.operator = Some(ch);
                self.operator_count = self.count.take();
                Vec::new()
            }
            'p' => {
                self.take_count();
                vec![VimCommand::Paste { after: true }]
            }
            'u' => {
                self.take_count();
                vec![VimCommand::Undo]
            }
            'D' => self.operate_motion('d', '$', buf),
            'C' => self.operate_motion('c', '$', buf),
            's' => self.operate_motion('c', 'l', buf),
            'S' => {
                self.operator = Some('c');
                self.normal_key('c', buf)
            }
            '~' => {
                let count = self.take_count();
                let to = col.saturating_add(count).min(buf.len(row));
                if to == col {
                    return Vec::new();
                }
                vec![
                    VimCommand::ToggleCase {
                        from: at(col),
                        to: at(to),
                    },
                    VimCommand::Move(clamp_normal(buf, at(to))),
                ]
            }
            _ => {
                self.clear_pending();
                Vec::new()
            }
        }
    }

    fn visual_key(&mut self, ch: char, buf: &VimBuffer<'_>) -> Vec<VimCommand> {
        match ch {
            'y' | 'd' => {
                let (from, to) = visual_range(buf, self.anchor.unwrap_or(buf.cursor));
                self.take_count();
                self.mode = VimMode::Normal;
                self.anchor = None;
                self.operate(ch, from, to, false)
            }
            _ => {
                self.clear_pending();
                Vec::new()
            }
        }
    }
}

/// The span a Visual selection covers, `to` exclusive: the character under the cursor is in it, so
/// `vy` takes the character the cursor rests on.
fn visual_range(buf: &VimBuffer<'_>, anchor: VimPosition) -> (VimPosition, VimPosition) {
    let cursor = buf.cursor;
    let (from, mut to) = if anchor <= cursor {
        (anchor, cursor)
    } else {
        (cursor, anchor)
    };
    to.col = to.col.saturating_add(1).min(buf.len(to.line));
    (from, to)
}

/// The Normal-mode cursor rests on a character, never past the end of its line.
fn clamp_normal(buf: &VimBuffer<'_>, pos: VimPosition) -> VimPosition {
    let line = pos.line.min(buf.lines.len().saturating_sub(1));
    VimPosition {
        line,
        col: pos.col.min(buf.len(line).saturating_sub(1)),
    }
}

/// The column of the first character that is not a space or tab, or of the end when there is none.
fn first_non_blank(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).count()
}

/// `0` whitespace, `1` word characters, `2` punctuation: the runs `w`, `b` and `e` step over.
fn class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// Vim's `w`: the first character of the next run of non-blanks.
fn word_right(line: &[char], col: usize) -> usize {
    let mut i = col;
    if let Some(&c) = line.get(i) {
        let start = class(c);
        if start != 0 {
            while i < line.len() && class(line[i]) == start {
                i += 1;
            }
        }
        while i < line.len() && class(line[i]) == 0 {
            i += 1;
        }
    }
    i
}

/// Vim's `b`: the first character of the run before the cursor.
fn word_left(line: &[char], col: usize) -> usize {
    if col == 0 {
        return 0;
    }
    let mut i = col - 1;
    while i > 0 && class(line[i]) == 0 {
        i -= 1;
    }
    if class(line[i]) == 0 {
        return i;
    }
    let run = class(line[i]);
    while i > 0 && class(line[i - 1]) == run {
        i -= 1;
    }
    i
}

/// Vim's `e`: the last character of the run the cursor runs into, or the cursor when none follows.
fn word_end(line: &[char], col: usize) -> usize {
    let mut i = col + 1;
    while i < line.len() && class(line[i]) == 0 {
        i += 1;
    }
    if i >= line.len() {
        return col;
    }
    let run = class(line[i]);
    while i + 1 < line.len() && class(line[i + 1]) == run {
        i += 1;
    }
    i
}
