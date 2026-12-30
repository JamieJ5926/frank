use std::borrow::Cow;

use frank_settings::panel::PanelTab;
use frank_tui_chat::chat::PanelLook;
use ratatui::text::Line;

use crate::{TabDef, TabSource, Title, empty_rows};

mod session_source;
mod sessions_list;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Sessions.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_sessions.clone()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource { document, look, .. } = *source;
    match document.sessions.as_deref() {
        Some(sessions) if !sessions.is_empty() => sessions_list::rows(source),
        _ => empty_rows(look, &look.theme.panel_empty),
    }
}
