use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
};

use super::Look;

/// Draws the scrollbar down column `x` over the rows of `rows`, the thumb over the rows of `thumb`.
pub(super) fn paint_scrollbar(
    frame: &mut Frame<'_>,
    look: &Look,
    x: u16,
    rows: Rect,
    thumb: &std::ops::Range<usize>,
) {
    let colour = |index: u8| Style::default().fg(Color::Indexed(index));
    for row in 0..rows.height {
        let (glyph, style) = if thumb.contains(&usize::from(row)) {
            (
                &look.theme.scrollbar_thumb,
                colour(look.theme.scrollbar_thumb_colour),
            )
        } else {
            (
                &look.theme.scrollbar_track,
                colour(look.theme.scrollbar_track_colour),
            )
        };
        frame.buffer_mut()[(x, rows.y + row)]
            .set_symbol(glyph)
            .set_style(style);
    }
}
