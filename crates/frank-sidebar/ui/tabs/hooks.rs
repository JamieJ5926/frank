#[path = "hook_live.rs"]
pub mod hook_live;

use std::cell::Cell;

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::ui::kit;
use super::Pane;

thread_local! {
    static SELECTED: Cell<usize> = const { Cell::new(0) };
}

const TXT: Color = Color::Indexed(252);
const DIM: Color = Color::Indexed(245);
const OK: Color = Color::Indexed(78);
const BAD: Color = Color::Indexed(203);
pub fn render(frame: &mut Frame<'_>, area: Rect, pane: Pane) {
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    let live = hook_live::snapshot();
    let enabled: Vec<_> = live.hooks.iter().filter(|hook| hook.enabled).collect();
    let selected = SELECTED.with(|selected| {
        let index = selected.get().min(enabled.len().saturating_sub(1));
        selected.set(index);
        index
    });
    let cursor = (pane == Pane::Tab).then_some(selected);
    let mut lines = vec![kit::section_header("Hooks", width, "guards · today"), Line::default()];

    if !live.loaded {
        lines.push(Line::from(Span::styled("Loading hooks…", Style::default().fg(DIM))));
    } else if width >= 100 {
        let left_width = (width - 4) / 2;
        let right_width = width - left_width - 4;
        let mut left = hook_rows(left_width, cursor, &live.hooks.iter().collect::<Vec<_>>(), &live);
        let mut right = refusal_rows(right_width, 4, &live);
        right.push(Line::default());
        right.extend(detail_rows(right_width, selected, &enabled, &live));
        let rows = left.len().max(right.len());
        left.resize(rows, Line::default());
        right.resize(rows, Line::default());
        for (left, right) in left.into_iter().zip(right) {
            let mut spans = left.spans;
            spans.push(Span::raw("  │ "));
            spans.extend(right.spans);
            lines.push(Line::from(spans));
        }
    } else {
        lines.extend(refusal_rows(width, 3, &live));
        lines.push(Line::default());
        lines.extend(hook_rows(width, cursor, &live.hooks.iter().collect::<Vec<_>>(), &live));
        lines.push(Line::default());
        lines.extend(detail_rows(width, selected, &enabled, &live));
    }

    lines.truncate(height);
    frame.render_widget(Paragraph::new(lines).style(Style::default().fg(TXT)), area);
}

pub fn handle_key(key: KeyCode) -> bool {
    match key {
        KeyCode::Char('j') => {
            let live = hook_live::snapshot();
            let enabled: Vec<_> = live.hooks.iter().filter(|hook| hook.enabled).collect();
            let count = enabled.len();
            if count > 0 {
                SELECTED.with(|selected| selected.set((selected.get() + 1) % count));
            }
            true
        }
        KeyCode::Char('k') => {
            let live = hook_live::snapshot();
            let enabled: Vec<_> = live.hooks.iter().filter(|hook| hook.enabled).collect();
            let count = enabled.len();
            if count > 0 {
                SELECTED.with(|selected| selected.set((selected.get() + count - 1) % count));
            }
            true
        }
        _ => false,
    }
}

fn hook_rows(width: usize, cursor: Option<usize>, hooks: &[&hook_live::HookInfo], _live: &hook_live::HookLive) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    let enabled: Vec<_> = hooks.iter().copied().filter(|hook| hook.enabled).collect();
    for (group, title) in [("pre", "Pre hooks"), ("post", "Post hooks"), ("other", "Other hooks")] {
        rows.push(kit::section_header(title, width, ""));
        for hook in hooks.iter().copied().filter(|hook| hook.group == group) {
            let is_selected = hook.enabled && enabled.iter().position(|enabled_hook| std::ptr::eq(*enabled_hook, hook)) == cursor;
            let rate = (hook.refused as f64) / (hook.fired.max(1) as f64);
            let color = if hook.enabled { OK } else { DIM };
            let marker = if is_selected { "▸ " } else { "  " };
            const NAME_WIDTH: usize = 14;
            let mut spans = vec![
                Span::styled(marker, Style::default().fg(TXT)),
                Span::styled("▍", Style::default().fg(color)),
                Span::styled(if hook.enabled { "✓" } else { "○" }, Style::default().fg(color)),
                Span::raw(" "),
                Span::styled(kit::clip(&hook.name, NAME_WIDTH), Style::default().fg(color)),
            ];
            let name_width = kit::cell_width(&kit::clip(&hook.name, NAME_WIDTH));
            let label_width = kit::cell_width(marker) + 1 + 1 + 1 + name_width;
            let tail_width = 3 + 6 + 2 + 2 + 7 + 2 + 6 + 1 + 4;
            spans.push(Span::raw(" ".repeat(width.saturating_sub(label_width + tail_width).max(1))));
            spans.push(Span::styled(format!("{:>3} fired  {:>2} refuse ", hook.fired, hook.refused), Style::default().fg(DIM)));
            spans.extend(kit::bar(rate, 6, &kit::HEAT).spans);
            spans.push(Span::raw(" "));
            spans.push(Span::styled(format!("{:>3.0}%", rate * 100.0), kit::heat(rate)));
            rows.push(Line::from(spans));
        }
    }
    if !hooks.iter().any(|hook| hook.enabled) {
        rows.push(Line::from(Span::styled("No hooks registered on the chat bus", Style::default().fg(DIM))));
    }
    rows
}

fn refusal_rows(width: usize, count: usize, live: &hook_live::HookLive) -> Vec<Line<'static>> {
    let suffix = if live.refusals.iter().any(|row| !row.reason.is_empty()) { "fix named" } else if live.refusals.is_empty() { "n/a" } else { "no fix" };
    let mut rows = vec![kit::section_header("Last refusals", width, suffix)];
    if live.refusals.is_empty() {
        rows.push(Line::from(Span::styled("No hook-attributed refusals", Style::default().fg(DIM))));
        return rows;
    }
    rows.push(Line::default());
    for refusal in live.refusals.iter().take(count) {
        let hook = refusal.hook.as_deref().unwrap_or("hook");
        let mut spans = Vec::new();
        if !refusal.time.is_empty() {
            spans.push(Span::styled(refusal.time.clone(), Style::default().fg(DIM)));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled("▍", Style::default().fg(BAD)));
        spans.push(Span::styled(hook.to_owned(), Style::default().fg(TXT)));
        if !refusal.agent.is_empty() {
            spans.push(Span::styled(format!(" · {}", refusal.agent), Style::default().fg(DIM)));
        }
        rows.push(Line::from(spans));
        let fix = if refusal.reason.is_empty() { "no fix" } else { "fix named" };
        let fix_color = if refusal.reason.is_empty() { BAD } else { OK };
        let message = kit::clip(&refusal.reason, width.saturating_sub(14));
        let gap = width.saturating_sub(kit::cell_width(&message) + kit::cell_width(fix)).max(1);
        rows.push(Line::from(vec![
            Span::styled(message, Style::default().fg(DIM)),
            Span::raw(" ".repeat(gap)),
            Span::styled(fix, Style::default().fg(fix_color)),
        ]));
    }
    rows
}

fn detail_rows(width: usize, selected: usize, enabled: &[&hook_live::HookInfo], live: &hook_live::HookLive) -> Vec<Line<'static>> {
    let Some(hook) = enabled.get(selected).copied() else {
        return vec![kit::section_header("Selected hook", width, ""), Line::from(Span::styled(live.reason.clone(), Style::default().fg(DIM)))];
    };
    let refusal = live.refusals.iter().find(|row| row.hook.as_deref() == Some(hook.name.as_str()));
    let last_refused = match refusal {
        Some(row) if !row.time.is_empty() => row.time.clone(),
        Some(row) if !row.reason.is_empty() => format!("denied · {}", row.reason),
        _ if hook.refused > 0 => "denied (reason not recorded)".into(),
        _ => "none".into(),
    };
    let state = if hook.enabled { "enabled" } else { "disabled" };
    let state_color = if hook.enabled { OK } else { DIM };
    let gap = width.saturating_sub(kit::cell_width(&hook.name) + kit::cell_width(state)).max(1);
    let mut rows = vec![
        kit::section_header("Selected hook", width, ""),
        Line::default(),
        Line::from(vec![
            Span::styled(hook.name.clone(), Style::default().fg(TXT).add_modifier(Modifier::BOLD)),
            Span::raw(" ".repeat(gap)),
            Span::styled(state, Style::default().fg(state_color)),
        ]),
        labeled(if hook.path.as_os_str().is_empty() { "Bus  " } else { "File  " }, if hook.path.as_os_str().is_empty() { "chat hook bus".to_owned() } else { hook.path.display().to_string() }),
        labeled("Guards  ", hook.description.clone()),
        labeled("Last refused  ", last_refused),
    ];
    if !live.hooks.is_empty() && !live.reason.is_empty() {
        rows.push(Line::from(Span::styled(live.reason.clone(), Style::default().fg(DIM))));
    }
    rows
}

fn labeled(label: &'static str, value: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(label, Style::default().fg(DIM)),
        Span::styled(value, Style::default().fg(TXT)),
    ])
}

