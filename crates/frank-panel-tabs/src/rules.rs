use super::*;
use frank_settings::panel::PanelTab;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Rules.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_rules.clone()
}

/// One line per rule that fired: its name, its count and its last matched text.
fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        rules, look: panel, ..
    } = *source;
    if rules.is_empty() {
        return empty_rows(panel, &panel.theme.panel_empty);
    }
    rules
        .iter()
        .map(|row| {
            Line::styled(
                format!(
                    "{} ×{} {}",
                    row.rule,
                    row.count,
                    row.last_matched.replace('\n', " ")
                ),
                Style::default().fg(Color::Indexed(panel.theme.panel_tab_dim)),
            )
        })
        .collect()
}
