use frank_panel_wire::SessionRowView;
use frank_tui::utils::visible_width;
use frank_tui_chat::chat::PanelLook;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::session_source::{self, Group};
use crate::models::roles_edit_table::{cell, clip};
use crate::{TabSource, count, heading, phase_tone, phase_word, tone_colour};

/// Cells of the state word: wide enough for the theme's longest default state word.
const STATE_CELLS: usize = 10;

pub fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    rows_at(source, frank_types::now_ms())
}

/// The SESSIONS heading, then one heading per group and one line per session, in the order the
/// document lists them. The live session's title carries the active mark.
pub(super) fn rows_at(source: &TabSource<'_>, now_ms: u64) -> Vec<Line<'static>> {
    let TabSource { document, look, width, .. } = *source;
    let sessions = document.sessions.as_deref().unwrap_or_default();
    let live = document.session.id.as_deref();
    let id_len = session_source::id_prefix_len(sessions.iter().map(|row| row.id.as_str()));
    let mut lines = Vec::with_capacity(sessions.len() + 2);
    lines.push(header(look, &summary(sessions, now_ms), usize::from(width)));
    let mut current = None;
    for row in sessions {
        let kind = session_source::group(row.state, row.last_event_ms, now_ms);
        if current != Some(kind) {
            lines.push(heading(look, session_source::heading(kind)));
            current = Some(kind);
        }
        lines.push(row_line(
            source,
            row,
            id_len,
            live == Some(row.id.as_str()),
            now_ms,
        ));
    }
    lines
}

/// `N active · N idle · N today`, counted over the rows the tab draws.
fn summary(sessions: &[SessionRowView], now_ms: u64) -> String {
    let (mut active, mut idle, mut today) = (0, 0, 0);
    for row in sessions {
        match session_source::group(row.state, row.last_event_ms, now_ms) {
            Group::Active => active += 1,
            Group::Idle => idle += 1,
            Group::EarlierToday => {}
        }
        if session_source::is_today(row.last_event_ms, now_ms) {
            today += 1;
        }
    }
    format!("{active} active · {idle} idle · {today} today")
}

/// The SESSIONS heading line: the title in the title colour, the summary in the label colour, then
/// a `─` rule in the border colour out to the tab's width.
fn header(look: &PanelLook, summary: &str, width: usize) -> Line<'static> {
    let title = Style::default()
        .fg(Color::Indexed(look.theme.panel_title))
        .add_modifier(look.column_header_style);
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let label = Style::default().fg(Color::Indexed(look.theme.panel_label));
    let border = Style::default().fg(Color::Indexed(look.theme.panel_border));
    let lead = format!("SESSIONS  {summary} ");
    let rule = width.saturating_sub(lead.chars().count());
    let mut spans = vec![
        Span::styled("SESSIONS", title),
        Span::styled("  ", body),
        Span::styled(summary.to_owned(), label),
        Span::styled(" ", body),
    ];
    if rule > 0 {
        spans.push(Span::styled("─".repeat(rule), border));
    }
    Line::from(spans)
}

/// One session on one line: the state word in its tone, the name with the active mark ahead of
/// it, the project, the model where the width holds it, then the age and the tokens flush right.
fn row_line(
    source: &TabSource<'_>,
    row: &SessionRowView,
    id_len: usize,
    active: bool,
    now_ms: u64,
) -> Line<'static> {
    let TabSource { look, width, .. } = *source;
    let width = usize::from(width);
    let wide = width >= 70;
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let value = Style::default().fg(Color::Indexed(look.theme.panel_value));
    let label = Style::default().fg(Color::Indexed(look.theme.panel_label));
    let state = phase_tone(row.state).map_or(label, |tone| {
        Style::default().fg(Color::Indexed(tone_colour(look, tone)))
    });
    let title = row
        .name
        .clone()
        .or_else(|| row.first_message.clone())
        .unwrap_or_else(|| session_source::id_prefix(&row.id, id_len).to_owned());
    let lead = if active {
        look.theme.panel_session_active_mark.clone()
    } else {
        " ".repeat(look.theme.panel_session_active_mark.chars().count())
    };
    let mut spans = vec![
        Span::styled(
            format!("{} ", cell(phase_word(look, row.state), STATE_CELLS)),
            state,
        ),
        Span::styled(
            format!(
                "{} ",
                cell(&format!("{lead} {title}"), if wide { 22 } else { 17 })
            ),
            value,
        ),
        Span::styled(cell(&row.project, 9), label),
    ];
    if wide {
        spans.push(Span::styled(
            cell(row.model.as_deref().unwrap_or_default(), 15),
            label,
        ));
    }
    let age = rfit(&session_source::age_text(row.last_event_ms, now_ms), 9);
    let tokens = rfit(&count(row.tokens, &source.tokens), 7);
    let used = spans
        .iter()
        .map(|span| visible_width(&span.content))
        .sum::<usize>()
        + visible_width(&age)
        + visible_width(&tokens);
    spans.push(Span::styled(" ".repeat(width.saturating_sub(used)), body));
    spans.push(Span::styled(age, label));
    spans.push(Span::styled(tokens, body));
    Line::from(spans)
}

/// `text` cut, then padded on the left to `cells`.
fn rfit(text: &str, cells: usize) -> String {
    let kept = clip(text, cells);
    format!("{}{kept}", " ".repeat(cells.saturating_sub(visible_width(&kept))))
}
