//! The `/plan-review` overlay: the plan in a framed, scrolling box. Enter leaves plan mode and
//! runs the plan; Esc closes the overlay and keeps planning.
//!
//! The overlay owns its keys, its scroll position and its frame, so the chat that hosts it never
//! learns the scroll rules. The chat hands `paint` a function from the inner width to the plan's
//! wrapped rows, so the rows are laid out for the frame they are drawn in. The state is a value the
//! chat holds, not a thread-local. The frame, the pinned key row and the position counter follow
//! the reference terminal UI's plan review overlay.

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::{Block, BorderType, Clear, Paragraph},
};

use crate::chat::look::Look;
use frank_tui::utils::{truncate_to_width, visible_width};

/// One key, as the overlay reads it. The chat maps its key events onto these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanKey {
    Enter,
    Esc,
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
    Other,
}

/// What one key did. `Execute` and `Close` are the decisions the chat acts on; `Scrolled` and
/// `Ignored` only redraw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanOutcome {
    /// Enter: leave plan mode and submit the execute prompt.
    Execute,
    /// Esc: close the overlay and stay in plan mode.
    Close,
    Scrolled,
    Ignored,
}

/// The words the frame draws: the title, the position template (`{from}`, `{to}` and `{total}`
/// are the first and last visible row and the row count) and the key row.
#[derive(Debug, Clone, Copy)]
pub struct PlanWords<'a> {
    pub title: &'a str,
    pub position: &'a str,
    pub footer: &'a str,
}

/// The overlay's open state and scroll position. A closed overlay paints nothing and ignores
/// every key.
#[derive(Debug, Clone)]
pub struct PlanReview {
    open: bool,
    /// The first visible row. A resize or a re-wrap keeps it; the paint clamps it into the plan.
    top: usize,
    /// Rows in the last painted plan, and the rows the last paint had to show them in.
    total: usize,
    view: usize,
}

impl Default for PlanReview {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanReview {
    pub fn new() -> Self {
        Self {
            open: false,
            top: 0,
            total: 0,
            view: 0,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the overlay at the top of the plan.
    pub fn open(&mut self) {
        self.open = true;
        self.total = 0;
        self.view = 0;
        self.top = 0;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// Reads one key. Every key is `Ignored` while the overlay is closed.
    pub fn handle(&mut self, key: PlanKey) -> PlanOutcome {
        if !self.open {
            return PlanOutcome::Ignored;
        }
        match key {
            PlanKey::Enter => {
                self.close();
                PlanOutcome::Execute
            }
            PlanKey::Esc => {
                self.close();
                PlanOutcome::Close
            }
            PlanKey::Up => self.scroll_to(self.top.saturating_sub(1)),
            PlanKey::Down => self.scroll_to(self.top.saturating_add(1)),
            PlanKey::PageUp => self.scroll_to(self.top.saturating_sub(self.page())),
            PlanKey::PageDown => self.scroll_to(self.top.saturating_add(self.page())),
            PlanKey::Top => self.scroll_to(0),
            PlanKey::Bottom => self.scroll_to(usize::MAX),
            PlanKey::Other => PlanOutcome::Ignored,
        }
    }

    /// Draws the plan over `area` while the overlay is open, in a rounded frame with `words.title`
    /// and the visible row range on the top rule and `words.footer` pinned on the bottom rule.
    /// `rows` lays the plan out at the frame's inner width. Nothing is drawn into an area too
    /// small for a frame.
    pub fn paint(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        rows: impl FnOnce(u16) -> Vec<Line<'static>>,
        words: PlanWords<'_>,
        look: &Look,
    ) {
        if !self.open || area.width < 3 || area.height < 3 {
            return;
        }
        let border = Style::default().fg(Color::Indexed(look.theme.input_border));
        let dim = Style::default().fg(Color::Indexed(look.theme.select_description));
        let inner = Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2);
        let lines = rows(inner.width);
        let shown = self.visible(lines, usize::from(inner.height));
        let position = words
            .position
            .replace("{from}", &shown.from.to_string())
            .replace("{to}", &shown.to.to_string())
            .replace("{total}", &self.total.to_string());
        let room = usize::from(inner.width).saturating_sub(2);
        let footer = footer_hints(words.footer, room);
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border)
            .title_top(
                Line::styled(
                    format!(" {} ", cut(words.title, room)),
                    Style::default().fg(Color::Indexed(look.theme.input_title_colour)),
                )
                .left_aligned(),
            )
            .title_top(Line::styled(format!(" {position} "), dim).right_aligned());
        if let Some(footer) = footer {
            block = block.title_bottom(Line::styled(format!(" {footer} "), dim).left_aligned());
        }
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(shown.rows).style(Style::default().fg(Color::Indexed(look.theme.body))),
            inner,
        );
    }

    /// Records the row count and the view height the scroll arithmetic reads, clamps `top` into
    /// the plan, and returns the rows the view shows with their 1-based range.
    fn visible(&mut self, lines: Vec<Line<'static>>, height: usize) -> Shown {
        self.total = lines.len();
        self.view = height;
        self.top = self.top.min(self.max_top());
        let end = (self.top + height).min(self.total);
        Shown {
            from: if self.total == 0 { 0 } else { self.top + 1 },
            to: end,
            rows: lines.into_iter().skip(self.top).take(height).collect(),
        }
    }

    fn scroll_to(&mut self, top: usize) -> PlanOutcome {
        self.top = top.min(self.max_top());
        PlanOutcome::Scrolled
    }

    fn page(&self) -> usize {
        self.view.max(1)
    }

    fn max_top(&self) -> usize {
        self.total.saturating_sub(self.view)
    }
}

struct Shown {
    from: usize,
    to: usize,
    rows: Vec<Line<'static>>,
}

/// The key row in `width` columns. Its hints are separated by ` · ` with the most important last,
/// so leading hints are dropped whole until the rest fits, and `None` means not even the last one
/// does. A key row with no separator is one piece of text and is cut with an ellipsis.
fn footer_hints(text: &str, width: usize) -> Option<String> {
    let mut rest = text;
    while visible_width(rest) > width {
        match rest.split_once(" · ") {
            Some((_, tail)) => rest = tail,
            None if rest.len() == text.len() => return Some(cut(text, width)),
            None => return None,
        }
    }
    Some(rest.to_owned())
}

/// Cuts `text` to `width` columns with an ellipsis, as the frame's rules are one row each.
fn cut(text: &str, width: usize) -> String {
    if visible_width(text) <= width {
        text.to_owned()
    } else {
        frank_tui::utils::strip_terminal_sequences(&truncate_to_width(text, width, "…", false))
    }
}
