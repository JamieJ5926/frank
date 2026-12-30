use std::cell::RefCell;

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::ui::kit;

#[path = "todo_live.rs"]
pub mod todo_live;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Row {
    Phase(usize),
    Task(usize, usize),
    Done(usize),
}

struct State {
    open: Vec<bool>,
    selected: usize,
    /// The body line and panel height the scroll last followed, so an unchanged cursor asks for nothing.
    followed: Option<(usize, u16)>,
}

thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State { open: Vec::new(), selected: 0, followed: None }) };
}

fn indexed(n: u8) -> Color {
    Color::Indexed(n)
}

fn rank(status: &str) -> u8 {
    match status {
        "in_progress" => 0,
        "blocked" => 1,
        "partial" => 3,
        "done" => 4,
        "removed" => 5,
        _ => 2,
    }
}

fn done_count(phase: &todo_live::Phase) -> usize {
    phase.items.iter().filter(|item| item.status == "done").count()
}

/// Task indices in display order.
fn task_order(phase: &todo_live::Phase) -> Vec<usize> {
    let mut order: Vec<usize> = (0..phase.items.len()).collect();
    order.sort_by_key(|&ti| rank(&phase.items[ti].status));
    order
}

/// The fold state the Todos tab draws its rows with. The docked Work body reads it so its TODOS rows match the tab's;
/// it changes nothing.
pub(crate) fn open_folds() -> Vec<bool> {
    STATE.with(|state| state.borrow().open.clone())
}

pub(crate) fn rows(phases: &[todo_live::Phase], open: &[bool]) -> Vec<Row> {
    let mut rows = Vec::new();
    for (pi, phase) in phases.iter().enumerate() {
        rows.push(Row::Phase(pi));
        if open.get(pi).copied().unwrap_or(true) {
            rows.extend(task_order(phase).into_iter().map(|ti| Row::Task(pi, ti)));
            if done_count(phase) > 0 { rows.push(Row::Done(pi)); }
        }
    }
    rows
}

fn phase_line(phase: &todo_live::Phase, is_open: bool) -> Line<'static> {
    let done = phase.items.iter().filter(|item| item.status == "done").count();
    let label = format!("{}{}", if is_open { "▾ " } else { "▸ " }, phase.name);
    Line::from(vec![
        Span::styled(label, Style::default().fg(indexed(117)).add_modifier(Modifier::BOLD)),
        Span::raw("  "),
        Span::styled(format!("{done}/{}", phase.items.len()), Style::default().fg(indexed(245))),
    ])
}

fn selected_line(line: Line<'static>, selected: bool, width: usize) -> Line<'static> {
    let mut line = kit::fit_line(line, width);
    if selected {
        for span in &mut line.spans { span.style = span.style.bg(indexed(237)); }
        line.style = line.style.bg(indexed(237));
    }
    line
}

fn task_line(item: &todo_live::Item, selected: bool, width: usize) -> Line<'static> {
    let glyph = match item.status.as_str() {
        "in_progress" => Span::styled("◐", Style::default().fg(indexed(39))),
        "blocked" => Span::styled("!", Style::default().fg(indexed(203))),
        "done" => Span::styled("✓", Style::default().fg(indexed(240))),
        _ => kit::state_dot(match item.status.as_str() { "in_progress" => "run", "done" => "done", "blocked" => "stall", "partial" => "stall", _ => "queue" }),
    };
    let text = match (item.status.as_str(), &item.reason) {
        ("blocked", Some(reason)) => format!("{} ({reason})", item.text),
        _ => item.text.clone(),
    };
    let style = match item.status.as_str() {
        "done" => Style::default().fg(indexed(240)),
        "removed" => Style::default().fg(indexed(245)),
        "in_progress" => Style::default().fg(indexed(220)).add_modifier(Modifier::BOLD),
        "blocked" => Style::default().fg(indexed(203)),
        "partial" => Style::default().fg(indexed(208)),
        _ => Style::default().fg(indexed(252)),
    };
    selected_line(Line::from(vec![
        Span::raw("  "),
        glyph,
        Span::raw(" "),
        Span::styled(text, style),
    ]), selected, width)
}

fn done_line(count: usize, selected: bool, width: usize) -> Line<'static> {
    let (head, _) = kit::tree_prefix("", true, 1);
    selected_line(Line::from(vec![
        head,
        Span::styled(format!("✓ done ({count})"), Style::default().fg(indexed(245))),
    ]), selected, width)
}

fn detail(item: Option<&todo_live::Item>, width: usize) -> Vec<Line<'static>> {
    let Some(item) = item else {
        return vec![kit::section_header("Selected task", width, "n/a"), Line::raw(""), Line::from(Span::styled("n/a", Style::default().fg(indexed(245))))];
    };
    let mut lines = vec![
        kit::section_header("Selected task", width, &item.status),
        Line::raw(""),
        Line::from(Span::styled(item.text.clone(), Style::default().fg(indexed(252)).add_modifier(Modifier::BOLD))),
        Line::raw(""),
        Line::from(Span::styled("Notes", Style::default().fg(indexed(245)))),
        Line::from(Span::styled(item.reason.clone().unwrap_or_else(|| "n/a".to_owned()), Style::default().fg(indexed(252)))),
        Line::raw(""),
    ];
    for (label, value) in [
        ("Started", item.started_at.as_deref().unwrap_or("n/a")),
        ("Blocked since", item.blocked_since.as_deref().unwrap_or("n/a")),
        ("Estimate", "n/a"),
    ] {
        lines.push(Line::from(vec![
            Span::styled(label, Style::default().fg(indexed(245))),
            Span::raw(" "),
            Span::styled(value.to_owned(), Style::default().fg(indexed(245))),
        ]));
    }
    lines.into_iter().map(|line| kit::fit_line(line, width)).collect()
}
fn readable_reason(reason: &str) -> String {
    if reason.contains("os error") || reason.contains("No such file or directory") {
        return "no todos yet".to_owned();
    }
    if reason.starts_with("todo data unavailable: no session JSONL found")
        || reason == "todo data unavailable: session directory is not configured"
    {
        return "no todos yet".to_owned();
    }
    reason.to_owned()
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let snapshot = todo_live::snapshot();
    render_phases(frame, area, &snapshot);
}

/// Deterministic render seam: draws a snapshot without touching the cache or the filesystem.
pub fn render_phases(frame: &mut Frame<'_>, area: Rect, snapshot: &todo_live::Snapshot) {
    let phases = &snapshot.phases;
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        if state.open.len() != phases.len() { state.open.resize(phases.len(), true); }
        let visible = rows(phases, &state.open);
        state.selected = state.selected.min(visible.len().saturating_sub(1));
        let selected = state.selected;
        let all_items: Vec<&todo_live::Item> = phases.iter().flat_map(|phase| phase.items.iter()).collect();
        let done = all_items.iter().filter(|item| item.status == "done").count();
        let total = all_items.len();
        let width = area.width as usize;
        let percent = if total == 0 {
            "0/0 · n/a".to_owned()
        } else {
            let pct = if done == total { 100 } else { ((2 * done * 100 + total) / (2 * total)).min(99) };
            format!("{done}/{total} · {pct}%")
        };
        let fraction = if total == 0 { 0.0 } else { done as f64 / total as f64 };
        let current = all_items.iter().find(|item| item.status == "in_progress").copied();
        let mut output = vec![
            kit::section_header("Todos", width, &format!("{} {} · {} {}", phases.len(), kit::plural(phases.len(), "phase", "phases"), total, kit::plural(total, "task", "tasks"))),
        ];
        let bar_width = width.saturating_sub(kit::cell_width("Overall ") + kit::cell_width(&percent) + 3).max(6);
        let mut overall = vec![Span::styled("Overall", Style::default().fg(indexed(245))), Span::raw(" ")];
        // An empty list has no progress to show, so its bar is blank; a track of full-block cells reads as full.
        if total == 0 {
            overall.push(Span::raw(" ".repeat(bar_width)));
        } else {
            overall.extend(kit::bar(fraction, bar_width, &kit::HEAT).spans);
        }
        overall.push(Span::raw(" "));
        overall.push(Span::styled(percent, kit::heat(fraction).add_modifier(Modifier::BOLD)));
        output.push(Line::from(overall));
        if !snapshot.reason.is_empty() { output.push(Line::from(Span::styled(format!("n/a · {}", readable_reason(&snapshot.reason)), Style::default().fg(indexed(245))))); }
        let selected_task = match visible.get(selected).copied() {
            Some(Row::Task(pi, ti)) => phases[pi].items.get(ti),
            _ => current,
        };
        if width >= 100 {
            let left_width = (width - 3) / 2;
            let right_width = width - left_width - 3;
            let mut left = Vec::new();
            for (ri, row) in visible.iter().copied().enumerate() {
                match row {
                    Row::Phase(pi) => left.push(selected_line(phase_line(&phases[pi], state.open[pi]), ri == selected, left_width)),
                    Row::Done(pi) => left.push(done_line(done_count(&phases[pi]), ri == selected, left_width)),
                    Row::Task(pi, ti) => {
                        let item = &phases[pi].items[ti];
                        left.push(task_line(item, ri == selected, left_width));
                    }
                }
            }
            let right = detail(selected_task, right_width);
            for index in 0..left.len().max(right.len()) {
                let mut spans = left.get(index).cloned().unwrap_or_else(|| Line::raw(" ".repeat(left_width))).spans;
                spans.push(Span::raw(" "));
                spans.push(Span::styled("│", Style::default().fg(kit::LINE)));
                spans.push(Span::raw(" "));
                spans.extend(right.get(index).cloned().unwrap_or_else(|| Line::raw(" ".repeat(right_width))).spans);
                output.push(Line::from(spans));
            }
        } else {
            for (ri, row) in visible.iter().copied().enumerate() {
                match row {
                    Row::Phase(pi) => output.push(selected_line(phase_line(&phases[pi], state.open[pi]), ri == selected, width)),
                    Row::Done(pi) => output.push(done_line(done_count(&phases[pi]), ri == selected, width)),
                    Row::Task(pi, ti) => {
                        let item = &phases[pi].items[ti];
                        output.push(task_line(item, ri == selected, width));
                    }
                }
            }
        }
        frame.render_widget(Paragraph::new(output), area);
    });
}

/// Body line of the cursor. `render` paints the header (two lines, three with a reason), then one line per
/// visible row, in that order.
fn cursor_line(snapshot: &todo_live::Snapshot, state: &State) -> Option<usize> {
    let visible = rows(&snapshot.phases, &state.open).len();
    if visible == 0 {
        return None;
    }
    let header = 2 + usize::from(!snapshot.reason.is_empty());
    Some(header + state.selected.min(visible - 1))
}

/// The body line the panel scroll must bring into view. It answers when the cursor's line or the
/// panel's height changed since the last paint: a key moves the line, a resize changes the height, and
/// a wheel turn changes neither, so a scroll away from the cursor is not pulled back.
pub fn follow_line(height: u16) -> Option<usize> {
    let snapshot = todo_live::snapshot();
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let line = cursor_line(&snapshot, &state)?;
        super::note_cursor_line(line);
        if state.followed == Some((line, height)) {
            return None;
        }
        state.followed = Some((line, height));
        Some(line)
    })
}

pub fn handle_key(key: KeyCode) -> bool {
    let snapshot = todo_live::snapshot();
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        if state.open.len() != snapshot.phases.len() { state.open.resize(snapshot.phases.len(), true); }
        let visible = rows(&snapshot.phases, &state.open);
        match key {
            KeyCode::Char('j') | KeyCode::Down => state.selected = state.selected.saturating_add(1).min(visible.len().saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => state.selected = state.selected.saturating_sub(1),
            KeyCode::Enter => if let Some(Row::Phase(index)) = visible.get(state.selected).copied()
                && !super::reveal_hidden_cursor()
            {
                state.open[index] = !state.open[index];
                state.selected = state.selected.min(rows(&snapshot.phases, &state.open).len().saturating_sub(1));
            },
            _ => return false,
        }
        true
    })
}

