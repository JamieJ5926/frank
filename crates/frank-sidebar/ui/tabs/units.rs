//! Units tab: a thin host for the live board in `units_sections`.

use ratatui::Frame;
use ratatui::layout::Rect;

use super::units_sections;
use crate::ui::orch::OrchStore;

/// The Units tab draws only the UNITS board: no Gates summary or Queue rows are stacked under it.
pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let store = OrchStore::cached();
    units_sections::render(frame, area, &store.board);
}

