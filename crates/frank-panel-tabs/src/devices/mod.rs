//! The Devices tab: one meter block per machine, the local one first.

use super::*;
use frank_settings::panel::PanelTab;

pub(super) mod meter_row;
pub(super) mod view;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Devices.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_devices.clone()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource { document, look, .. } = *source;
    let Some(devices) = document.devices.as_deref().filter(|d| !d.is_empty()) else {
        return empty_rows(look, &look.theme.panel_empty);
    };
    let mut rows = Vec::new();
    for (index, device) in devices.iter().enumerate() {
        if index > 0 {
            rows.push(Line::default());
        }
        rows.extend(view::block(device, look));
    }
    rows
}
