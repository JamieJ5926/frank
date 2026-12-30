use super::*;
use frank_settings::panel::PanelTab;
use frank_panel_wire::QueueKind;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Queue.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_queue.clone()
}

/// The waiting items in the order the daemon sends them. A count header, then one line per item.
/// Steering and follow-up rows lead with their kind; the daemon's turn, lane and build rows draw
/// their text alone. Line breaks are flattened to spaces.
fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let look = source.look;
    let items = match &source.document.queue {
        Some(items) if !items.is_empty() => items,
        _ => return empty_rows(look, &look.theme.panel_queue_empty),
    };
    let mut lines = vec![Line::styled(
        look.theme
            .panel_queue_count
            .replace("{count}", &items.len().to_string()),
        Style::default().fg(Color::Indexed(look.theme.panel_title)),
    )];
    lines.extend(items.iter().map(|item| {
        let kind = match item.kind {
            QueueKind::Steering => Some(&look.theme.panel_queue_steering),
            QueueKind::FollowUp => Some(&look.theme.panel_queue_follow_up),
            QueueKind::DaemonTurn | QueueKind::Lane | QueueKind::BuildSlot => None,
        };
        let text = Span::styled(
            item.text.replace(['\r', '\n'], " "),
            Style::default().fg(Color::Indexed(look.theme.panel_body)),
        );
        match kind {
            Some(kind) => Line::from(vec![
                Span::styled(
                    format!("{kind} "),
                    Style::default().fg(Color::Indexed(look.theme.panel_label)),
                ),
                text,
            ]),
            None => Line::from(text),
        }
    }));
    lines
}
