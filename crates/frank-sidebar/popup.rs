//! Old Frank's popup card, lifted verbatim (AGENTS.md rule 17): `paint_popup` and
//! `panel_card_block` in earlier Frank's `crates/frank_tui/src/ratatui_scene.rs` (lines 601-612)
//! and `crates/frank_tui/src/panel_chrome.rs` (lines 155-162). A `Clear`, a rounded bordered card
//! titled with the active tab, and its shaded interior. Only the colours change: they come from the
//! seam palette instead of old Frank's constants. The column draws inside the card's inner rect.

use ratatui::Frame;
use ratatui::buffer::{Buffer, CellDiffOption, CellWidth};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding};

use crate::ui::{strip, theme};

/// The card's frame, from `panel_card_block`: a rounded border, the title in bold, the hint on the
/// bottom border, and `padding` cells of horizontal padding inside it. An empty hint leaves the
/// bottom border whole. Border, title and interior come from the seam palette.
pub fn card_block(title: &str, hint: &str, padding: u16) -> Block<'static> {
    let palette = theme::current();
    let colour = match palette.focus_accent {
        Some(accent) if crate::focused() => accent,
        _ => palette.divider,
    };
    let card = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(colour))
        .title(format!(" {title} "))
        .title_style(Style::new().fg(palette.title).add_modifier(Modifier::BOLD))
        .padding(Padding::horizontal(padding));
    if hint.is_empty() {
        card
    } else {
        card.title_bottom(format!(" {hint} "))
    }
}

/// Blanks each two-column character that starts in the column just left of `area`. It covers the
/// card's left border, and ratatui's diff never sends that cell to the terminal. A linked cell's
/// symbol holds the escape sequences, so its width is the cell's forced one, dropped with them.
fn blank_wide_left_of(buf: &mut Buffer, area: Rect) {
    let Some(x) = area.x.checked_sub(1) else {
        return;
    };
    for y in area.top()..area.bottom() {
        if let Some(cell) = buf.cell_mut((x, y)).filter(|cell| cell.cell_width() > 1) {
            cell.set_symbol(" ").set_diff_option(CellDiffOption::None);
        }
    }
}

/// Draws the card over `area` and the info column inside its inner rect. An area under 3 by 3
/// draws nothing, as `paint_popup` does. `rows` are the body of a tab whose face is `Rows`.
pub fn draw_popup(frame: &mut Frame<'_>, area: Rect, hint: &str, padding: u16, rows: &[Line<'static>]) {
    if area.width < 3 || area.height < 3 {
        return;
    }
    blank_wide_left_of(frame.buffer_mut(), area);
    frame.render_widget(Clear, area);
    let block = card_block(&strip::label_at(crate::active()), hint, padding);
    let inner = block.inner(area);
    let fill = Rect {
        x: area.x + 1,
        y: area.y + 1,
        width: area.width - 2,
        height: area.height - 2,
    };
    frame.render_widget(Block::default().style(Style::new().bg(theme::Palette::DEFAULT.surface)), fill);
    frame.render_widget(block, area);
    crate::draw(frame, inner, None, rows);
}
