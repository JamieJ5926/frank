//! The Inbox tab's folder line and list: the folder segments, one line per row, the scroll window
//! and the cursor step.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{DIM_TEXT, FG, FOLDER_COUNT, FOLDERS, GOLD, HOT, InboxRow, InboxTab, SELECTION, TAB_SEL_BG, TAB_SEL_FG};
use crate::ui::kit;

const SEP: &str = " · ";

/// A folder's segment text: its label, its count, and ` ●U` when some of its rows are unread.
fn segment_text(tab: &InboxTab, index: usize) -> String {
    let folder = tab.folders[index];
    let unread = if folder.unread > 0 { format!(" ●{}", folder.unread) } else { String::new() };
    format!("{} {}{unread}", FOLDERS[index].0, folder.count)
}

/// Column start and end of each folder segment on the folder line.
pub fn folder_spans(tab: &InboxTab, width: usize) -> [(usize, usize); FOLDER_COUNT] {
    let mut spans = [(0, 0); FOLDER_COUNT];
    let mut start = 1;
    for (index, span) in spans.iter_mut().enumerate() {
        let end = start + kit::cell_width(&segment_text(tab, index));
        *span = (start.min(width), end.min(width));
        start = end + kit::cell_width(SEP);
    }
    spans
}

/// The folder line: the segments joined by ` · `, fitted to `width` (`kit::fit_fields`), so a narrow row drops whole
/// segments from the right and ends with `…`. The selected folder is bold on the tab
/// selection colours; the others are FG when they have unread rows, else dim.
pub fn folder_line(tab: &InboxTab, selected: usize, width: usize) -> Line<'static> {
    let texts: Vec<String> = (0..FOLDER_COUNT).map(|index| segment_text(tab, index)).collect();
    let sep = Span::styled(SEP, Style::default().fg(DIM_TEXT));
    let mut spans = vec![Span::raw(" ")];
    // A segment holds no separator, so the fitted line splits back into its segments: piece i is folder i.
    for (index, piece) in kit::fit_fields(&texts, SEP, width.saturating_sub(1)).split(SEP).enumerate() {
        if index > 0 {
            spans.push(sep.clone());
        }
        let folder = tab.folders[index];
        let style = if index == selected {
            Style::default().fg(TAB_SEL_FG).bg(TAB_SEL_BG).add_modifier(Modifier::BOLD)
        } else if folder.unread > 0 {
            Style::default().fg(FG)
        } else {
            Style::default().fg(DIM_TEXT)
        };
        spans.push(Span::styled(piece.to_owned(), style));
    }
    Line::from(spans)
}

/// Text padded with spaces, or clipped, to exactly `width` cells.
fn padded(text: &str, width: usize) -> String {
    let clipped = kit::clip(text, width);
    let fill = width.saturating_sub(kit::cell_width(&clipped));
    format!("{clipped}{}", " ".repeat(fill))
}

/// One mail line, `width` cells: rail, glyph, sender (12 cells), subject, then the time in the last
/// five cells, left-aligned. The selected row fills its whole width with the selection colour.
pub fn row_line(row: &InboxRow, selected: bool, width: usize) -> Line<'static> {
    let time_width = kit::cell_width(&row.time).max(5);
    let base = if selected { Style::default().bg(SELECTION) } else { Style::default() };
    let rail = if row.unread { Span::styled("▌", base.fg(kit::HEADER)) } else { Span::styled(" ", base) };
    let glyph_color = if row.urgent { HOT } else { GOLD };
    let subject = if row.urgent { format!("! {}", row.subject) } else { row.subject.clone() };
    let subject_style = if row.urgent {
        base.fg(HOT).add_modifier(Modifier::BOLD)
    } else {
        base.fg(FG)
    };
    Line::from(vec![
        rail,
        Span::styled(" ", base),
        Span::styled(row.glyph.to_string(), base.fg(glyph_color)),
        Span::styled(" ", base),
        Span::styled(padded(&row.sender, 12), base.fg(kit::DIM)),
        Span::styled(" ", base),
        Span::styled(padded(&subject, width.saturating_sub(18 + time_width)), subject_style),
        Span::styled(" ", base),
        Span::styled(padded(&row.time, time_width), base.patch(super::time::time_style(row))),
    ])
}

/// The first list row to draw so that the cursor stays inside `height` rows. The cursor sits near
/// the middle of the window, and the window never runs past the last row.
pub fn window_start(len: usize, cursor: usize, height: usize) -> usize {
    cursor
        .saturating_sub(height.saturating_sub(1).min(height / 2))
        .min(len.saturating_sub(height))
}

/// The cursor moved by `delta`, clamped to the rows; 0 when there are none.
pub fn step(cursor: usize, len: usize, delta: isize) -> usize {
    cursor.saturating_add_signed(delta).min(len.saturating_sub(1))
}
