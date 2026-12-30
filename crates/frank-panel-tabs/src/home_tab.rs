//! The Home tab: first under `panel.design = redesign`, its body drawn by the sidebar's own renderer.

use std::borrow::Cow;

use frank_settings::panel::PanelDesign;
use frank_tui_chat::chat::PanelLook;
use ratatui::text::Line;

use crate::{ColumnFace, ColumnTab, Registry, TabDef, TabSource, Title};

/// The tab's label, in the strip and in the docked column.
pub const TITLE: &str = "Home";

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed("home"),
    title: Title::Themed(title),
    rows,
};

/// Home's docked-column tab: its label and the sidebar's native renderer.
pub const COLUMN_TAB: ColumnTab = ColumnTab {
    id: Cow::Borrowed("home"),
    label: Cow::Borrowed(TITLE),
    short: Cow::Borrowed(TITLE),
    face: ColumnFace::Native,
};

fn title(_look: &PanelLook) -> String {
    TITLE.to_owned()
}

/// The sidebar draws Home's body natively; the rows face has nothing to draw.
fn rows(_source: &TabSource<'_>) -> Vec<Line<'static>> {
    Vec::new()
}

/// The registry with Home added, ahead of the built-in tabs and the column, under redesign.
pub fn with_home(
    design: PanelDesign,
    mut defs: Vec<TabDef>,
    mut column: Vec<ColumnTab>,
) -> Registry {
    if matches!(design, PanelDesign::Redesign) {
        defs.insert(0, TAB);
        column.insert(0, COLUMN_TAB);
    }
    Registry { defs, column }
}

impl Registry {
    /// The built-in tabs before the extension tabs, Home included under redesign.
    pub fn head(&self) -> usize {
        self.defs
            .iter()
            .take_while(|def| matches!(&def.id, Cow::Borrowed(_)))
            .count()
    }
}
