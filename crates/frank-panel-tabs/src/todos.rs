use super::*;
use frank_settings::panel::PanelTab;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Todos.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_todos.clone()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        texts,
        look: panel,
        preview_rows,
        ..
    } = *source;
    let marks = TodoMarks::panel(panel, texts);
    let phases = document.todos.as_deref().unwrap_or_default();
    if phases.iter().all(|phase| phase.items.is_empty()) {
        return empty_rows(panel, &panel.theme.panel_empty_todos);
    }
    let mut rows = Vec::new();
    for phase in phases {
        let done = phase
            .items
            .iter()
            .filter(|item| item.status == TodoItemStatus::Completed)
            .count();
        rows.push(heading(
            panel,
            &panel
                .theme
                .panel_todo_heading
                .replace("{phase}", &phase.phase.replace('\n', " "))
                .replace("{done}", &done.to_string())
                .replace("{total}", &phase.items.len().to_string()),
        ));
        let shown = if preview_rows == 0 {
            phase.items.len()
        } else {
            phase.items.len().min(preview_rows)
        };
        for item in &phase.items[..shown] {
            rows.push(todo_line(
                &marks,
                item.status,
                &item.text,
                item.blocker.as_deref(),
            ));
        }
        let hidden = phase.items.len() - shown;
        if hidden > 0 {
            rows.push(Line::styled(
                panel
                    .theme
                    .panel_todo_card_more
                    .replace("{count}", &hidden.to_string()),
                Style::default().fg(Color::Indexed(panel.theme.panel_tab_dim)),
            ));
        }
    }
    rows
}
