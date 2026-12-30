use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::live_turn;
use crate::ui::kit;

/// The Queue block: a heading with the count (`Queue ──── 3 queued`), then one line per held follow-up.
/// Reads this process's queue only; the `--tab` child spawned for pane mode sees an empty queue.
pub fn lines(width: usize) -> Vec<Line<'static>> {
    let rows = live_turn::queued_texts();
    let mut lines = vec![kit::section_header("Queue", width, &format!("{} queued", rows.len()))];
    lines.extend(rows.iter().map(|text| Line::from(kit::clip(text, width))));
    lines
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    frame.render_widget(Paragraph::new(lines(usize::from(area.width))), area);
}
