//! OSC 8 hyperlinks over painted transcript cells. Ratatui drops control characters from a
//! span, so a link cannot ride in the text: after the rows are drawn, each linked cell's symbol
//! is wrapped in the open and close sequences, and its width is forced to the glyph's own so the
//! diff counts the columns the terminal advances, not the escape bytes.

use std::num::NonZeroU16;

use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

use super::selection::LinkRun;

/// Wraps the cells each of `links` covers. `links[row]` are the runs of row `row` of `area`.
/// Terminals treat the cells that share an OSC 8 `id` as one link, so the id is the address of the
/// run's `url` allocation: one parsed link shares it across every row it wraps onto and keeps it
/// while the view scrolls, and two links to one target hold two allocations.
pub fn stamp(buffer: &mut Buffer, area: Rect, links: &[Vec<LinkRun>]) {
    for (row, runs) in links.iter().enumerate() {
        let Ok(offset) = u16::try_from(row) else {
            break;
        };
        let y = area.y.saturating_add(offset);
        if y >= area.bottom() {
            break;
        }
        for run in runs.iter().filter(|run| safe(&run.url)) {
            let id = run.url.as_ptr() as usize;
            let open = format!("\x1b]8;id=f{id:x};{}\x1b\\", run.url);
            let mut carry = false;
            for column in run.start..run.end.min(area.width) {
                let Some(cell) = buffer.cell_mut((area.x + column, y)) else {
                    continue;
                };
                let symbol = cell.symbol().to_owned();
                let width = symbol.width();
                if carry {
                    carry = false;
                    continue;
                }
                carry = width > 1;
                let forced = NonZeroU16::new(u16::try_from(width.max(1)).unwrap_or(1))
                    .expect("width is at least one");
                cell.set_symbol(&format!("{open}{symbol}\x1b]8;;\x1b\\"));
                cell.set_diff_option(CellDiffOption::ForcedWidth(forced));
            }
        }
    }
}

/// A target an escape sequence can carry: no control character may end the sequence early.
fn safe(url: &str) -> bool {
    !url.is_empty() && !url.chars().any(char::is_control)
}
