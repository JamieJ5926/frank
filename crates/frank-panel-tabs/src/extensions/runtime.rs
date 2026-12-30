//! The rows an extension tab draws: the body it published, read from `document.extensions`.

use frank_panel_wire::{ExtensionTabView, PanelState};
use ratatui::style::{Color, Style};
use ratatui::text::Line;

use super::super::{TabSource, empty_rows};

/// The tab a loaded extension published under `id`, if the document still carries it.
fn tab<'a>(document: &'a PanelState, id: &str) -> Option<&'a ExtensionTabView> {
    document
        .extensions
        .as_ref()?
        .tabs
        .iter()
        .find(|tab| tab.id == id)
}

/// The body rows of the extension tab `source.tab`, one per published line. A tab the document
/// no longer carries, or one with an empty body, draws the theme's `empty` row.
pub fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        tab: id,
        ..
    } = *source;
    let Some(view) = tab(document, id) else {
        return empty_rows(look, &look.theme.panel_empty);
    };
    if view.body.is_empty() {
        return empty_rows(look, &look.theme.panel_empty);
    }
    let style = Style::default().fg(Color::Indexed(look.theme.panel_body));
    view.body
        .lines()
        .map(|line| Line::styled(line.to_owned(), style))
        .collect()
}
