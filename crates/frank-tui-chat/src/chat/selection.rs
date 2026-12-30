//! Drag selection over the transcript. Every painted row carries a `RowMap` that says which of
//! its columns hold the entry's text (not the rail, a card border or a code fence) and how the
//! row joins the one above it, so a selection copies the logical text: a soft wrap rejoins with
//! the space the wrap dropped, and a hard line break stays a break.
//!
//! Endpoints are `Point`s in transcript rows, counted from the first row of the first entry, so
//! they hold while the view scrolls or new rows stream in below. Ported from a reference terminal
//! UI at a pinned revision: its column-slice and raw-line-join copy, its line highlight, and its
//! per-row highlight over the visible range. Reshaped: the reference keeps a parallel
//! raw-line table per frame, Frank stores the map beside each row the painter builds, and the
//! colours are theme keys blended over the cell's own colours, not a blend of the accent colour.

use super::palette;
use super::panel::HudPlace;
use super::screen::part_rect;
use super::transcript::EntrySpan;
use frank_tui::fx::{FxPart, FxTargets};
use ratatui::buffer::CellWidth;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

/// How a row's text joins the row above it in the copied text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Join {
    /// The row holds no text (a border, a fence, a rule, a hint): it adds nothing and breaks nothing.
    Skip,
    /// The row starts a new logical line.
    Line,
    /// The row continues the line above after a wrap that dropped this many source spaces.
    Space(usize),
    /// The row continues the line above after a word broken in the middle.
    Glue,
}

/// Where the text of one painted row sits. Columns are display columns of the painted line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowMap {
    pub start: u16,
    pub end: u16,
    pub join: Join,
    /// The text keeps every space it painted (a user's literal text): copy keeps the spaces at
    /// the row's end and a row of only spaces, instead of trimming them.
    pub verbatim: bool,
}

impl RowMap {
    /// A row with no text: the blank row between two entries, an empty line.
    pub const BLANK: RowMap = RowMap {
        start: 0,
        end: 0,
        join: Join::Line,
        verbatim: false,
    };
    /// A row that is all border or hint.
    pub const SKIP: RowMap = RowMap {
        start: 0,
        end: 0,
        join: Join::Skip,
        verbatim: false,
    };
}

/// An OSC 8 hyperlink over the display columns `start..end` of a painted row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRun {
    pub start: u16,
    pub end: u16,
    /// The target, in the allocation the parsed link made: runs of one link share it.
    pub url: std::sync::Arc<str>,
}

/// One painted row and the map of its text.
#[derive(Debug, Clone)]
pub struct Row {
    pub line: Line<'static>,
    pub map: RowMap,
    pub links: Vec<LinkRun>,
    /// The child id a click on this painted row opens, `None` when it opens nothing.
    pub target: Option<std::sync::Arc<str>>,
    /// The row is a later painted line of the logical line above, though `map.join` breaks the
    /// copied text there: a wrapped table row. The reading place counts logical lines, so that
    /// the count is the same at every width.
    pub continued: bool,
}

impl Row {
    /// A row whose text runs from column `start` to the end of the line as built. Spans pushed
    /// afterwards (a stream cursor, a repeat count) are not part of the text.
    pub fn text(line: Line<'static>, start: usize, join: Join) -> Self {
        // Not `line.width()`, which misses the column ratatui adds for a halfwidth sound mark.
        let end = line_pieces(&line).map(|(_, width)| width).sum();
        Self::within(line, start, end, join)
    }

    /// A row whose text runs from column `start` to column `end`.
    pub fn within(line: Line<'static>, start: usize, end: usize, join: Join) -> Self {
        Self {
            map: RowMap {
                start: clamp_col(start),
                end: clamp_col(end.max(start)),
                join,
                verbatim: false,
            },
            line,
            links: Vec::new(),
            target: None,
            continued: false,
        }
    }

    /// A row of border, fence or hint: painted, never selected text.
    pub fn chrome(line: Line<'static>) -> Self {
        Self {
            line,
            map: RowMap::SKIP,
            links: Vec::new(),
            target: None,
            continued: false,
        }
    }

    /// This row with the hyperlinks its cells carry.
    pub fn with_links(mut self, links: Vec<LinkRun>) -> Self {
        self.links = links;
        self
    }

    /// This row with its text kept verbatim (see [`RowMap::verbatim`]).
    pub fn with_verbatim(mut self, verbatim: bool) -> Self {
        self.map.verbatim = verbatim;
        self
    }

    /// This row with the child id a click on it opens.
    pub fn with_target(mut self, id: impl Into<std::sync::Arc<str>>) -> Self {
        self.target = Some(id.into());
        self
    }
}

pub(super) fn clamp_col(col: usize) -> u16 {
    u16::try_from(col).unwrap_or(u16::MAX)
}

/// The joins of the rows `pieces` that `wrap_text_with_ansi` made of `text`, which it cut at spaces
/// (dropping them) or inside a word. A piece that follows a line break in `text` starts a line,
/// one that follows dropped whitespace joins with a space, and one that follows nothing joins glued.
/// A piece that cannot be found in `text` (ANSI codes changed it) joins with a space.
pub fn soft_joins(text: &str, pieces: &[String]) -> Vec<Join> {
    let mut joins = Vec::with_capacity(pieces.len());
    let mut rest = text;
    for (index, piece) in pieces.iter().enumerate() {
        if piece.is_empty() {
            joins.push(Join::Line);
            if index > 0 {
                let line_end = rest.trim_start_matches([' ', '\t']);
                rest = line_end
                    .strip_prefix("\r\n")
                    .or_else(|| line_end.strip_prefix(['\r', '\n']))
                    .unwrap_or(rest);
            }
            continue;
        }
        let (gap, body) = if piece.starts_with(char::is_whitespace) {
            let body = rest.trim_start_matches(['\r', '\n']);
            (&rest[..rest.len() - body.len()], body)
        } else {
            let body = rest.trim_start();
            (&rest[..rest.len() - body.len()], body)
        };
        let join = if index == 0 || gap.contains(['\r', '\n']) {
            Join::Line
        } else if gap.is_empty() {
            Join::Glue
        } else {
            Join::Space(1)
        };
        match body.strip_prefix(piece.as_str()) {
            Some(after) => {
                joins.push(join);
                rest = after;
            }
            None => {
                joins.push(if join == Join::Line {
                    Join::Line
                } else {
                    Join::Space(1)
                });
                rest = "";
            }
        }
    }
    joins
}

/// A position in the transcript: a row, and a display column in that row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Point {
    pub row: usize,
    pub col: u16,
}

/// The text a drag covers, from `anchor` where the press landed to `head` where the pointer is.
/// `generation` names the row layout the points were taken in, so a selection from before a
/// resize or a look change is dropped instead of covering other text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Point,
    pub head: Point,
    pub generation: u64,
}

impl Selection {
    pub fn start(at: Point, generation: u64) -> Self {
        Self {
            anchor: at,
            head: at,
            generation,
        }
    }

    /// The endpoints in reading order.
    pub fn ordered(&self) -> (Point, Point) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// A press and release on one spot covers nothing.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// What the last frame painted of the transcript: where, which rows, and what covers it. The
/// mouse turns a screen position into a `Point` through this.
#[derive(Debug, Clone)]
pub struct Viewport {
    /// The cells the transcript text filled, without the scrollbar column.
    pub area: Rect,
    /// The transcript row painted on the first row of `area`.
    pub top: usize,
    /// The transcript row each entry's first row sat at in the frame's chat window; see `Window::tops`.
    pub tops: Vec<usize>,
    /// One map per painted row, from the top.
    pub maps: Vec<RowMap>,
    /// One click target per painted row, parallel to `maps`.
    pub targets: Vec<Option<std::sync::Arc<str>>>,
    /// The row layout these rows came from.
    pub generation: u64,
    /// A card drawn over the transcript, which a press does not reach through.
    pub covered: Option<Rect>,
    /// Where each surface's effect plays this frame; empty when the tree view covers the screen.
    pub fx: FxTargets,
    /// The caret cell this frame set, `None` when the frame hides the caret. An effect-only frame sets it again.
    pub caret: Option<(u16, u16)>,
    /// The inner rect of the ask picker's preview card, `None` when the ask has no preview or the card is not drawn.
    pub preview: Option<Rect>,
    /// The scrollbar column this frame drew, `None` when no bar is drawn.
    pub bar: Option<u16>,
    /// The jump-to-latest cue row this frame drew, `None` when no cue is drawn.
    pub cue: Option<Rect>,
    /// The HUD card rect of the last paint, `None` when no card is drawn.
    pub hud: Option<Rect>,
    /// Rows of the HUD card wider than the card's content width before the cut, at the last paint.
    pub hud_unclipped: usize,
    /// The place the card was drawn at (the resolved place, after the fallback to top when the chat
    /// would be too narrow), `None` when no card is drawn.
    pub hud_place: Option<HudPlace>,
    /// The top bar's session tabs this frame drew, as (rect, session id), in drawing order.
    pub tabs: Vec<(Rect, String)>,
    /// The row this frame drew for a reply scrolled above the view, and the entry of that reply;
    /// `None` when no such reply is above the view. A press on the row, or ctrl+home, goes to the reply.
    pub answer: Option<(Rect, usize)>,
    /// Each pending tool card on screen, by card id, with its window span. [`Viewport::pending_rects`]
    /// turns them into the rows a running effect paints.
    pub pending_tools: Vec<(String, EntrySpan)>,
}

impl Viewport {
    /// The rect each pending tool card on screen paints, narrowed to `part`, keyed by card id. It is
    /// the same geometry the surface effects use for a transcript entry.
    pub fn pending_rects(&self, part: FxPart) -> Vec<(String, Rect)> {
        self.pending_tools
            .iter()
            .filter_map(|(id, span)| Some((id.clone(), part_rect(self.area, span, part)?)))
            .collect()
    }

    /// The point under a screen position, `None` outside the painted rows or under the card.
    pub fn point_at(&self, column: u16, row: u16) -> Option<Point> {
        let inside = column >= self.area.x
            && column < self.area.x.saturating_add(self.area.width)
            && row >= self.area.y
            && usize::from(row - self.area.y) < self.maps.len();
        let under_card = self
            .covered
            .is_some_and(|card| card.contains(Position::new(column, row)));
        (inside && !under_card).then(|| Point {
            row: self.top + usize::from(row - self.area.y),
            col: column - self.area.x,
        })
    }

    /// The child id the painted row under a screen position opens, `None` where `point_at` is `None`.
    pub fn target_at(&self, column: u16, row: u16) -> Option<std::sync::Arc<str>> {
        self.point_at(column, row)?;
        self.targets
            .get(usize::from(row - self.area.y))
            .and_then(Clone::clone)
    }

    /// The point nearest a screen position while a drag runs: above the rows is the start of the
    /// first, below them is the end of the last. `None` when nothing is painted.
    pub fn point_near(&self, column: u16, row: u16) -> Option<Point> {
        let last = self.maps.len().checked_sub(1)?;
        if row < self.area.y {
            return Some(Point {
                row: self.top,
                col: 0,
            });
        }
        let rel = usize::from(row - self.area.y);
        if rel > last {
            return Some(Point {
                row: self.top + last,
                col: self.area.width,
            });
        }
        Some(Point {
            row: self.top + rel,
            col: column.saturating_sub(self.area.x).min(self.area.width),
        })
    }
}

/// The grapheme clusters of one span's `text`, each with the columns ratatui paints it in: the
/// width of the whole cluster, none for a control character, which it drops. Ratatui paints span
/// by span, so a cluster never crosses one. Every column of a painted row is counted here.
fn pieces(mut text: &str) -> impl Iterator<Item = (&str, usize)> {
    std::iter::from_fn(move || {
        let bytes = text.as_bytes();
        let first = *bytes.first()?;
        // ASCII before ASCII is a cluster of its own, so plain text is never segmented.
        let (len, width) = if first.is_ascii() && bytes.get(1).is_none_or(u8::is_ascii) {
            (1, usize::from(!first.is_ascii_control()))
        } else {
            let cluster = text.graphemes(true).next()?;
            let width = if cluster.contains(char::is_control) {
                0
            } else {
                usize::from(cluster.cell_width())
            };
            (cluster.len(), width)
        };
        let (head, tail) = text.split_at(len);
        text = tail;
        Some((head, width))
    })
}

/// [`pieces`] of every span of `line`, in order.
fn line_pieces<'a>(line: &'a Line<'_>) -> impl Iterator<Item = (&'a str, usize)> {
    line.spans.iter().flat_map(|span| pieces(&span.content))
}

/// Whether a cluster of `width` cells at `col` is inside `lo..hi`. A wide cluster is in when any
/// of its cells is, and a zero-width one follows the cell it attaches to. One at `start`, where
/// the row's text begins, has no such cell and goes with the first.
fn covered(col: usize, width: usize, start: usize, lo: usize, hi: usize) -> bool {
    if width == 0 {
        (col > lo || (col == start && lo == start && hi > lo)) && col <= hi
    } else {
        col < hi && col + width > lo
    }
}

/// The columns of row `row` that `selection` covers, empty when it covers none.
fn columns(selection: &Selection, row: usize, map: RowMap) -> (usize, usize) {
    let (start, end) = selection.ordered();
    if row < start.row || row > end.row || map.join == Join::Skip {
        return (0, 0);
    }
    let lo = if row == start.row {
        usize::from(start.col).max(usize::from(map.start))
    } else {
        usize::from(map.start)
    };
    let hi = if row == end.row {
        usize::from(end.col).min(usize::from(map.end))
    } else {
        usize::from(map.end)
    };
    (lo, hi)
}

/// How the selection recolours a cell: the cell's background moves `bg_blend` percent of the way
/// to `bg`, and its text colour `fg_blend` percent of the way to `fg`, so code keeps its own
/// colours and its block's shape. A cell with no colour of its own takes `bg` and `fg` outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionPaint {
    pub bg: u8,
    pub fg: u8,
    pub bg_blend: u8,
    pub fg_blend: u8,
}

impl SelectionPaint {
    fn apply(&self, cell: Style) -> Style {
        let bg = match cell.bg {
            Some(Color::Indexed(base)) => palette::mix(base, self.bg, self.bg_blend),
            _ => self.bg,
        };
        let fg = match cell.fg {
            Some(Color::Indexed(base)) => {
                Color::Indexed(palette::mix(base, self.fg, self.fg_blend))
            }
            Some(other) => other,
            None => Color::Indexed(self.fg),
        };
        cell.fg(fg).bg(Color::Indexed(bg))
    }
}

/// Paints the selection over the painted rows `lines`, whose first row is transcript row `top`.
pub fn highlight(
    lines: &mut [Line<'static>],
    maps: &[RowMap],
    top: usize,
    selection: &Selection,
    paint: &SelectionPaint,
) {
    for (index, (line, map)) in lines.iter_mut().zip(maps).enumerate() {
        let (lo, hi) = columns(selection, top + index, *map);
        if hi > lo {
            *line = restyle(line, usize::from(map.start), lo, hi, paint);
        }
    }
}

/// `line` with the cells in `lo..hi` painted by `paint`. Spans split where the selection starts
/// and ends and merge where neighbours end up with one style. `start` is where the text begins.
fn restyle(
    line: &Line<'static>,
    start: usize,
    lo: usize,
    hi: usize,
    paint: &SelectionPaint,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::with_capacity(line.spans.len() + 2);
    let mut text = String::new();
    let mut current: Option<Style> = None;
    let mut col = 0;
    for span in &line.spans {
        let selected = paint.apply(span.style);
        for (piece, width) in pieces(&span.content) {
            let used = if covered(col, width, start, lo, hi) {
                selected
            } else {
                span.style
            };
            if current != Some(used) {
                if let Some(done) = current {
                    spans.push(Span::styled(std::mem::take(&mut text), done));
                }
                current = Some(used);
            }
            text.push_str(piece);
            col += width;
        }
    }
    if let Some(done) = current {
        spans.push(Span::styled(text, done));
    }
    Line {
        spans,
        style: line.style,
        alignment: line.alignment,
    }
}

/// How many characters other than whitespace the text columns of `line` hold: a count that wrapping
/// at another width does not change.
pub(super) fn text_len(line: &Line<'_>, map: RowMap) -> usize {
    let (lo, hi) = (usize::from(map.start), usize::from(map.end));
    let mut len = 0;
    let mut col = 0;
    for (piece, width) in line_pieces(line) {
        if covered(col, width, lo, lo, hi) {
            len += piece.chars().filter(|ch| !ch.is_whitespace()).count();
        }
        col += width;
    }
    len
}

/// The characters of `line` in `lo..hi`. `map` says where the row's text begins.
pub(super) fn slice(line: &Line<'_>, map: RowMap, lo: usize, hi: usize) -> String {
    let start = usize::from(map.start);
    let mut out = String::new();
    let mut col = 0;
    for (piece, width) in line_pieces(line) {
        if covered(col, width, start, lo, hi) {
            out.push_str(piece);
        }
        col += width;
    }
    out
}

/// The text `selection` covers. `rows` are the transcript rows from `selection`'s first row on, each
/// with its map. Rows join as their maps say, and trailing spaces, which pad a card row or a code
/// line out to the pane, are cut from every row.
pub fn copy_text<'a>(
    rows: impl Iterator<Item = (&'a Line<'static>, RowMap)>,
    selection: &Selection,
) -> String {
    let (first, last) = selection.ordered();
    let mut out = String::new();
    let mut started = false;
    for (offset, (line, map)) in rows.enumerate() {
        let row = first.row + offset;
        if row > last.row {
            break;
        }
        if map.join == Join::Skip {
            continue;
        }
        let (lo, hi) = columns(selection, row, map);
        let text = slice(line, map, lo, hi);
        let text = if map.verbatim {
            text.as_str()
        } else {
            text.trim_end()
        };
        if started {
            match map.join {
                Join::Line => out.push('\n'),
                Join::Space(gap) if !text.is_empty() => {
                    out.extend(std::iter::repeat_n(' ', gap));
                }
                Join::Skip | Join::Space(_) | Join::Glue => {}
            }
        }
        started = true;
        out.push_str(text);
    }
    out
}
