use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crossterm::event::KeyCode;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::agent_colors::project_colour;
use super::agents::tab_project_colour_keys;
use super::session_source;
use crate::panel_data::session_bridge::{DaemonAvailability, PanelAction, SessionRow, SessionSnapshot};
use crate::ui::redesign::sessions::{cursor_position, drawn_order, painted_height};
use crate::ui::kit::{cell_width, clip, clip_line, row, section_header, LINE};
use crate::ui::projects::{project_colour_index, project_label};

/// Selected entry keyed by session id (or `project:<dir>` for group
/// headers), so a refresh that reorders rows keeps the same selection.
/// Shared process state, not thread-local: Detail's background refresh reads
static SELECTED_ID: Mutex<Option<String>> = Mutex::new(None);

thread_local! {
    /// Collapse state keyed by group identity (the project label), so a
    /// background reorder cannot move a toggle onto the wrong group.
    static OPEN: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

fn snapshot() -> SessionSnapshot {
    session_source::snapshot()
}

pub(crate) fn selected_id() -> Option<String> {
    SELECTED_ID.lock().ok().and_then(|guard| guard.clone())
}

fn set_selected_id_value(id: Option<String>) {
    if let Ok(mut guard) = SELECTED_ID.lock() {
        *guard = id;
    }
}

/// The widest one-column layout. The keys lay the body out at it, since the cursor stops and their order
/// are the same at every width.
const ONE_COLUMN: u16 = 99;

/// What the cursor can be on: a drawn project heading or a drawn session.
#[derive(Clone, Copy)]
enum Entry {
    Project(usize),
    Session(usize),
}

/// The repository folder a row groups, names and colours by: its `repo_dir`, or its `project_dir` when it names none.
pub(crate) fn repo_of(session: &SessionRow) -> &str {
    if session.repo_dir.is_empty() { &session.project_dir } else { &session.repo_dir }
}

fn grouped(sessions: &[SessionRow]) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        if let Some((_, indices)) = groups
            .iter_mut()
            .find(|(project, _)| project == repo_of(session))
        {
            indices.push(index);
        } else {
            groups.push((repo_of(session).to_owned(), vec![index]));
        }
    }
    groups
}

fn activity_age(session: &SessionRow, now: SystemTime) -> Option<Duration> {
    now.duration_since(session.mtime?).ok()
}

pub(crate) fn activity_text(session: &SessionRow, now: SystemTime) -> String {
    let Some(age) = activity_age(session, now) else {
        return "age unknown".to_owned();
    };
    if age < Duration::from_secs(60) {
        "just now".to_owned()
    } else if age < Duration::from_secs(3600) {
        format!("{}m ago", age.as_secs() / 60)
    } else if age < Duration::from_secs(86_400) {
        format!("{}h ago", age.as_secs() / 3600)
    } else {
        format!("{}d ago", age.as_secs() / 86_400)
    }
}

pub(crate) fn day_group(session: &SessionRow, now: SystemTime) -> &'static str {
    let Some(mtime) = session.mtime else {
        return "Older";
    };
    let session_date = chrono::DateTime::<chrono::Local>::from(mtime).date_naive();
    let today = chrono::DateTime::<chrono::Local>::from(now).date_naive();
    if session_date == today {
        "Today"
    } else if session_date == today.pred_opt().unwrap_or(today) {
        "Yesterday"
    } else {
        "Older"
    }
}
fn past_row_time(session: &SessionRow, now: SystemTime) -> String {
    let Some(mtime) = session.mtime else {
        return "unknown".to_owned();
    };
    let local = chrono::DateTime::<chrono::Local>::from(mtime);
    if day_group(session, now) == "Older" {
        local.format("%b %d").to_string()
    } else {
        local.format("%H:%M").to_string()
    }
}
pub(crate) fn is_active(session: &SessionRow, now: SystemTime) -> bool {
    match activity_age(session, now) {
        Some(age) => session.activity.mid_turn() || age <= Duration::from_secs(600),
        None => session.activity.mid_turn(),
    }
}

/// What both Sessions bodies say above their rows: why there is none, or that the rows shown are
/// from before a failed read.
pub(crate) fn empty_note(snap: &SessionSnapshot) -> Option<&'static str> {
    if !snap.rows.is_empty() {
        snap.read_failed.then_some("Read failed: may be out of date.")
    } else if !snap.loaded {
        Some("Loading sessions…")
    } else if snap.read_failed {
        Some("Cannot read the session folder.")
    } else if snap.daemon == DaemonAvailability::Unavailable {
        Some("No sessions found (daemon unavailable)")
    } else {
        Some("No sessions yet.")
    }
}

fn session_provider(model: &str) -> &'static str {
    let model = model.to_ascii_lowercase();
    if model.starts_with("gpt-")
        || model.starts_with("codex")
        || model.starts_with("o1")
        || model.starts_with("o3")
    {
        "codex"
    } else if model.starts_with("claude-") {
        "claude"
    } else if model.starts_with("deepseek-") {
        "deepseek"
    } else if model.starts_with("muse-") {
        "openrouter"
    } else {
        "unknown"
    }
}

fn active_line(
    session: &SessionRow,
    now: SystemTime,
    _max_messages: usize,
) -> Line<'static> {
    let title = if session.title.is_empty() {
        "Untitled session"
    } else {
        &session.title
    };
    let state_glyph = if session.activity.mid_turn() {
        crate::ui::kit::state_dot("run")
    } else {
        crate::ui::kit::state_dot("wait")
    };
    let model_name = if session.model.is_empty() {
        "n/a"
    } else {
        match session.model.as_str() {
            "gpt-6-luna" => "gpt-6",
            "claude-sonnet-5-5" => "sonnet",
            "claude-opus-5-5" => "opus",
            "deepseek-v4.1-flash" => "deepseek",
            "muse-spark-1.3" => "muse",
            other => other,
        }
    };
    let uptime = activity_text(session, now);
    let spans = vec![
        Span::raw("  └─ "),
        state_glyph,
        Span::raw(" "),
        Span::styled(
            title.to_owned(),
            Style::default()
                .fg(Color::Rgb(220, 220, 220))
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled("▍n/a", Style::default().fg(Color::Rgb(200, 200, 200))),
        Span::raw(" "),
        Span::styled(
            model_name.to_owned(),
            Style::default().fg(crate::ui::kit::provider_color(session_provider(
                &session.model,
            ))),
        ),
        Span::styled(
            format!(" {uptime:>4}·?L "),
            Style::default().fg(Color::Rgb(128, 128, 128)),
        ),
        Span::styled("■■■ ", Style::default().fg(crate::ui::kit::REMAINDER)),
        Span::styled(
            match session.cost {
                Some(cost) => format!("${cost:.2}"),
                None => "n/a".to_owned(),
            },
            Style::default().fg(Color::Rgb(128, 128, 128)),
        ),
    ];
    Line::from(spans)
}

/// Painted rows, and each cursor stop among them with its row index.
type Section = (Vec<Line<'static>>, Vec<(usize, Entry)>);

/// The basename of a project directory: the name its title and its past rows' suffix show.
pub(crate) fn project_basename(dir: &str) -> &str {
    dir.rsplit('/').next().unwrap_or(dir)
}

/// The repository folders `sessions` name, sorted: the surface's own keys, which `project_colour` resolves after the paths the
/// Agents tree lists. A colour is keyed by the full folder, so two projects with one basename keep two colours.
pub(crate) fn project_names(sessions: &[SessionRow]) -> BTreeSet<&str> {
    sessions.iter().map(repo_of).collect()
}

/// The project colours one Sessions surface draws with: `listed`, the Agents tree's project keys, and `others`, which is
/// `listed` with the folders this surface names. A project the Agents tree names draws its Agents colour; a session-only one
/// resolves among `others`, so it never takes a slot an Agents project holds.
pub(crate) struct SurfaceColours<'a> {
    listed: BTreeSet<&'a str>,
    others: BTreeSet<&'a str>,
}

impl<'a> SurfaceColours<'a> {
    pub(crate) fn new(keys: &'a BTreeSet<String>, sessions: &'a [SessionRow]) -> Self {
        let listed: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
        let others: BTreeSet<&str> = listed.iter().copied().chain(project_names(sessions)).collect();
        Self { listed, others }
    }

    /// The title colour of project `key`: the registry's, else the palette's.
    pub(crate) fn colour(&self, key: &str) -> Color {
        project_colour_index(key)
            .map(Color::Indexed)
            .unwrap_or_else(|| project_colour(key, &self.listed, &self.others))
    }
}

fn active_rows(
    groups: &[(String, Vec<usize>)],
    open: &[bool],
    sessions: &[SessionRow],
    colours: &SurfaceColours,
    now: SystemTime,
    width: usize,
) -> Section {
    let mut stops = Vec::new();
    let active_count = sessions
        .iter()
        .filter(|session| is_active(session, now))
        .count();
    let max_messages = sessions
        .iter()
        .map(|session| session.msg_count)
        .max()
        .unwrap_or(0);
    let mut output = vec![
        section_header("Active", width, &format!("{active_count} sessions")),
        Line::default(),
    ];
    for (group, (project, indices)) in groups.iter().enumerate() {
        let active_indices: Vec<_> = indices
            .iter()
            .copied()
            .filter(|&index| is_active(&sessions[index], now))
            .collect();
        if active_indices.is_empty() {
            continue;
        }
        let is_open = open.get(group).copied().unwrap_or(true);
        let title = Style::default()
            .fg(colours.colour(project))
            .add_modifier(Modifier::BOLD);
        let name = project_label(project).unwrap_or_else(|| project.clone());
        let header = Line::from(vec![
            Span::styled(if is_open { "▾ " } else { "▸ " }, title),
            Span::styled(name, title),
        ]);
        stops.push((output.len(), Entry::Project(group)));
        output.push(header);
        if !is_open {
            continue;
        }
        for &index in &active_indices {
            stops.push((output.len(), Entry::Session(index)));
            output.push(active_line(
                &sessions[index],
                now,
                max_messages,
            ));
        }
    }
    (output.into_iter().map(|line| clip_line(line, width)).collect(), stops)
}

fn past_rows(
    sessions: &[SessionRow],
    colours: &SurfaceColours,
    now: SystemTime,
    width: usize,
) -> Section {
    let mut stops = Vec::new();
    let past_count = sessions
        .iter()
        .filter(|session| !is_active(session, now))
        .count();
    let mut output = vec![
        section_header("Past", width, &format!("{past_count} recent")),
        Line::default(),
    ];
    let mut days: Vec<(&'static str, Vec<usize>)> = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        if is_active(session, now) {
            continue;
        }
        let label = day_group(session, now);
        if let Some((_, indices)) = days.iter_mut().find(|(day, _)| *day == label) {
            indices.push(index);
        } else {
            days.push((label, vec![index]));
        }
    }

    let mut counts = vec![0; days.len()];
    let mut remaining: usize = 30;
    for count in &mut counts {
        if remaining == 0 {
            break;
        }
        *count = 1;
        remaining -= 1;
    }
    for (count, (_, indices)) in counts.iter_mut().zip(&days) {
        let additional = indices.len().saturating_sub(*count).min(remaining);
        *count += additional;
        remaining -= additional;
    }

    for ((label, indices), count) in days.iter().zip(counts) {
        if count == 0 {
            continue;
        }
        output.push(Line::from(Span::styled(
            *label,
            Style::default().fg(Color::Rgb(128, 128, 128)),
        )));
        for &index in indices.iter().take(count) {
            let session = &sessions[index];
            let time = past_row_time(session, now);
            let title = if session.title.is_empty() {
                "Untitled session"
            } else {
                &session.title
            };
            let project = project_label(repo_of(session)).unwrap_or_else(|| project_basename(repo_of(session)).to_owned());
            let cost = match session.cost {
                Some(cost) => format!("${:.2}", cost),
                None => "n/a".to_owned(),
            };
            let outcome = session.outcome.as_deref().unwrap_or("n/a");
            let duration = session
                .duration
                .map(format_duration)
                .unwrap_or_else(|| "n/a".to_owned());
            let full_left = format!(" {time} {title} · {project}");
            // The project closes the left, so its offset is the unclipped length less its own; `clip` keeps the left's
            // start, so this offset holds whether or not the left was cut.
            let name_at = full_left.len() - project.len();
            let model = if session.model.is_empty() {
                "n/a"
            } else {
                session.model.as_str()
            };
            let stats = format!("{:>2}t {model} {cost} ", session.turn_count);
            let tail = format!(" {outcome} {duration}");
            let right = format!("{stats}{tail}");
            let left = clip(
                &full_left,
                width.saturating_sub(cell_width(&right) + 1).max(6),
            );
            // The left's visible text, without the padding `clip` adds. A cut left ends in its `…`, which is not the
            // name's text: the name is shown only up to the cut, so the prefix's own length (less that mark) is its end.
            let visible = left.trim_end();
            let kept = if visible == full_left {
                visible.len()
            } else {
                visible.strip_suffix('…').unwrap_or(visible).len()
            };
            let text = row(&left, &right, width);
            let outcome_start = text.rfind(&format!(" {outcome} ")).unwrap_or(text.len());
            let outcome_color = match session.outcome.as_deref() {
                Some(value)
                    if value.contains('✓')
                        || value.contains("landed")
                        || value == "Answer"
                        || value == "done"
                        || value == "ok" =>
                {
                    Color::Rgb(95, 215, 95)
                }
                Some("crashed") | Some("fail") | Some("Error") | Some("error") => {
                    Color::Rgb(255, 95, 95)
                }
                Some("stopped")
                | Some("handoff")
                | Some("Cancelled")
                | Some("BudgetExceeded")
                | Some("wait") => Color::Rgb(255, 215, 0),
                Some(_) => Color::Rgb(255, 215, 0),
                None => Color::Rgb(128, 128, 128),
            };
            let outcome_end = outcome_start + format!(" {outcome} ").len();
            let before = &text[..outcome_start + 1];
            let after = &text[outcome_end - 1..];
            // The project's visible name, up to where the left was cut, in its colour; the rest of the row stays grey.
            let name_end = kept.min(before.len());
            let (lead, name, tail) = if name_at < name_end {
                (&before[..name_at], &before[name_at..name_end], &before[name_end..])
            } else {
                (before, "", "")
            };
            stops.push((output.len(), Entry::Session(index)));
            output.push(Line::from(vec![
                Span::styled(
                    lead.to_owned(),
                    Style::default()
                        .fg(Color::Rgb(128, 128, 128)),
                ),
                Span::styled(
                    name.to_owned(),
                    Style::default().fg(colours.colour(repo_of(session))).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    tail.to_owned(),
                    Style::default()
                        .fg(Color::Rgb(128, 128, 128)),
                ),
                Span::styled(
                    outcome.to_owned(),
                    Style::default().fg(outcome_color),
                ),
                Span::styled(
                    after.to_owned(),
                    Style::default()
                        .fg(Color::Rgb(128, 128, 128)),
                ),
            ]));
        }
    }
    // Every shown past session is one stop, so the rest are what the cap left out.
    let hidden = past_count - stops.len();
    if hidden > 0 {
        // The popup, `frank panel` and `frank --tab` name no more row, so they take the default theme's wording.
        let text = super::MORE_ROW.with_borrow(|(template, _)| {
            let template = if template.is_empty() { "…{count} more" } else { template };
            template.replace("{count}", &hidden.to_string())
        });
        output.push(Line::from(Span::styled(text, Style::default().fg(Color::Rgb(128, 128, 128)))));
    }
    (output.into_iter().map(|line| clip_line(line, width)).collect(), stops)
}

fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else if seconds < 86_400 {
        format!("{}h {}m", seconds / 3_600, (seconds % 3_600) / 60)
    } else {
        format!("{}d {}h", seconds / 86_400, (seconds % 86_400) / 3_600)
    }
}

fn detail_rows(
    selected: Option<Entry>,
    groups: &[(String, Vec<usize>)],
    sessions: &[SessionRow],
    now: SystemTime,
    width: usize,
) -> Vec<Line<'static>> {
    let selected_session = match selected {
        Some(Entry::Session(index)) => Some(&sessions[index]),
        Some(Entry::Project(group)) => groups
            .get(group)
            .and_then(|(_, indices)| indices.first())
            .map(|&index| &sessions[index]),
        None => None,
    };
    let Some(session) = selected_session else {
        return vec![
            section_header("Session Detail", width, ""),
            Line::default(),
            Line::from(Span::styled(
                "Select a session to inspect.",
                Style::default().fg(Color::Rgb(128, 128, 128)),
            )),
        ];
    };
    let label = |name: &'static str, value: String| {
        Line::from(vec![
            Span::styled(name, Style::default().fg(Color::Rgb(128, 128, 128))),
            Span::styled(" ", Style::default().fg(Color::Rgb(128, 128, 128))),
            Span::styled(value, Style::default().fg(Color::Rgb(220, 220, 220))),
        ])
    };
    let unavailable = |name: &'static str, reason: &'static str| {
        Line::from(vec![
            Span::styled(name, Style::default().fg(Color::Rgb(128, 128, 128))),
            Span::styled(" ", Style::default().fg(Color::Rgb(128, 128, 128))),
            Span::styled("n/a", Style::default().fg(Color::Rgb(128, 128, 128))),
            Span::styled(
                format!(" ({reason})"),
                Style::default().fg(Color::Rgb(95, 95, 95)),
            ),
        ])
    };
    let mut output = vec![section_header("Session Detail", width, ""), Line::default()];
    output.push(label("id      ", session.id.clone()));
    output.push(label(
        "jsonl   ",
        session
            .path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unavailable (no journal on disk)".to_owned()),
    ));
    if !session.title.is_empty() {
        output.push(label("title   ", session.title.clone()));
    }
    output.push(label("project ", session.project_dir.clone()));
    if !session.started.is_empty() {
        output.push(label("started ", session.started.clone()));
    }
    output.push(label(
        "last    ",
        session
            .outcome
            .clone()
            .unwrap_or_else(|| "n/a (last event summary unavailable)".to_owned()),
    ));
    output.push(label(
        "lanes   ",
        "n/a (lane metadata unavailable)".to_owned(),
    ));
    output.push(label("activity", activity_text(session, now)));
    output.push(label("messages", session.msg_count.to_string()));
    if !session.model.is_empty() {
        output.push(label("model   ", session.model.clone()));
    }
    match session.cost {
        Some(cost) => output.push(label("cost    ", format!("${cost:.4}"))),
        None => output.push(unavailable("cost    ", "cost data not present in session")),
    }
    match session.outcome.as_deref() {
        Some(outcome) => output.push(label("outcome ", outcome.to_owned())),
        None => output.push(unavailable("outcome ", "outcome not present in session")),
    }
    match session.duration {
        Some(duration) => output.push(label("duration", format_duration(duration))),
        None => output.push(unavailable("duration", "session timestamps unavailable")),
    }
    output.push(label(
        "status  ",
        if session.activity.mid_turn() {
            "Running"
        } else {
            "Complete"
        }
        .to_owned(),
    ));
    output.push(label(
        "path    ",
        session
            .path
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unavailable (no journal on disk)".to_owned()),
    ));
    output
        .into_iter()
        .map(|line| clip_line(line, width))
        .collect()
}

/// The painted body at one width, with the cursor's stops in drawing order.
struct Body {
    lines: Vec<Line<'static>>,
    /// Each stop's line in `lines`.
    stops: Vec<(usize, Entry)>,
    /// The index in `stops` of the selected one.
    cursor: usize,
    groups: Vec<(String, Vec<usize>)>,
    open: Vec<bool>,
}

fn body(snap: &SessionSnapshot, width: u16) -> Body {
    let sessions = &snap.rows;
    let groups = grouped(sessions);
    let keys = tab_project_colour_keys();
    let colours = SurfaceColours::new(&keys, sessions);
    let open = open_flags(&groups);
    let now = SystemTime::now();
    let active_count = sessions
        .iter()
        .filter(|session| is_active(session, now))
        .count();
    let idle_count = sessions
        .iter()
        .filter(|session| is_active(session, now) && !session.activity.mid_turn())
        .count();
    let today_rows: Vec<_> = sessions
        .iter()
        .filter(|session| day_group(session, now) == "Today")
        .collect();
    let today_count = today_rows.len();
    let today_cost = if today_rows.is_empty() {
        "$0.00".to_owned()
    } else if today_rows.iter().all(|session| session.cost.is_some()) {
        format!(
            "${:.2}",
            today_rows
                .iter()
                .filter_map(|session| session.cost)
                .sum::<f64>()
        )
    } else {
        "n/a".to_owned()
    };
    let subtitle = match (snap.loaded, snap.daemon) {
        (false, _) => "loading",
        (true, DaemonAvailability::Available) => "daemon · roots and projects",
        (true, DaemonAvailability::Unavailable) => "daemon unavailable · disk only",
    };
    let head = [
        section_header("Sessions", usize::from(width), subtitle),
        Line::default(),
        Line::from(vec![
            Span::styled(
                format!("{active_count} active"),
                Style::default()
                    .fg(Color::Rgb(220, 220, 220))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  ·  {idle_count} idle  ·  {today_count} today  ·  {today_cost} today"),
                Style::default().fg(Color::Rgb(128, 128, 128)),
            ),
        ]),
        Line::default(),
    ];
    let mut lines = head.to_vec();
    if let Some(note) = empty_note(snap) {
        lines.push(Line::from(Span::styled(
            note,
            Style::default().fg(Color::Rgb(128, 128, 128)),
        )));
    }
    let stops;
    let cursor;
    if width >= 100 {
        let widths = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(Rect::new(0, 0, width, 1));
        let left_width = widths[0].width.saturating_sub(2) as usize;
        let right_width = widths[1].width.saturating_sub(2) as usize;
        let (mut left, left_stops) = active_rows(&groups, &open, sessions, &colours, now, left_width);
        // Both panes end at their own content: the body is painted into a scratch terminal, which
        // kit::measure_scratch grows until the paint stops filling it, so padding to its height
        // made every paint 4,000 rows tall (`1-44/4000`).
        let (mut right, right_stops) = past_rows(sessions, &colours, now, right_width);
        let in_left = left_stops.len();
        let mut all: Vec<_> = left_stops.into_iter().chain(right_stops).collect();
        cursor = cursor_stop(&all, sessions, &groups);
        let selected = all.get(cursor).copied();
        if let Some((line, _)) = selected {
            highlight(if cursor < in_left { &mut left[line] } else { &mut right[line] });
        }
        right.extend(detail_rows(selected.map(|(_, entry)| entry), &groups, sessions, now, right_width));
        for (line, _) in &mut all {
            *line += lines.len();
        }
        stops = all;
        let height = left.len().max(right.len());
        left.resize(height, Line::from(" ".repeat(left_width)));
        right.resize(height, Line::from(" ".repeat(right_width)));
        lines.extend(
            left.into_iter()
                .zip(right)
                .map(|(left, right)| {
                    let padding = left_width.saturating_sub(left.width());
                    let mut spans = left.spans;
                    if padding > 0 {
                        spans.push(Span::raw(" ".repeat(padding)));
                    }
                    spans.push(Span::styled(" │ ", Style::default().fg(LINE)));
                    spans.extend(right.spans);
                    Line::from(spans)
                }),
        );
    } else {
        let (active, active_stops) = active_rows(&groups, &open, sessions, &colours, now, usize::from(width));
        let (past, past_stops) = past_rows(sessions, &colours, now, usize::from(width));
        let active_at = lines.len();
        lines.extend(active);
        lines.push(Line::default());
        let past_at = lines.len();
        lines.extend(past);
        stops = active_stops
            .into_iter()
            .map(|(line, entry)| (active_at + line, entry))
            .chain(past_stops.into_iter().map(|(line, entry)| (past_at + line, entry)))
            .collect::<Vec<_>>();
        cursor = cursor_stop(&stops, sessions, &groups);
        if let Some(&(line, _)) = stops.get(cursor) {
            highlight(&mut lines[line]);
        }
    }
    Body { lines, stops, cursor, groups, open }
}

fn highlight(line: &mut Line<'static>) {
    for span in &mut line.spans {
        span.style = span.style.bg(Color::Indexed(237));
    }
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    frame.render_widget(Paragraph::new(body(&snapshot(), area.width).lines), area);
}

/// The line of the cursor's row when the body is painted into a panel `width` by `height`, which a body
/// taller than the panel narrows by the scrollbar's two columns (`kit::render_scratch_scrolled`).
pub(super) fn cursor_line(width: u16, height: u16) -> Option<usize> {
    let snap = snapshot();
    let mut painted = body(&snap, width);
    if painted.lines.len() > usize::from(height) {
        painted = body(&snap, width.saturating_sub(2));
    }
    painted.stops.get(painted.cursor).map(|&(line, _)| line)
}

pub fn handle_key(key: KeyCode, page: usize) -> bool {
    // The wheel may have taken the cursor's row off screen: Enter then only brings it back.
    if key == KeyCode::Enter && super::reveal_hidden_cursor() {
        return true;
    }
    // One snapshot for the whole key handling: a background refresh between
    // reads could reorder rows and pair one row's index with another's id.
    let snap = snapshot();
    let sessions = &snap.rows;
    // The redesign body draws no project headings, so its cursor walks the rows as drawn.
    if crate::ui::strip::is_redesign() {
        let order = drawn_order(sessions, SystemTime::now());
        if order.is_empty() {
            return false;
        }
        let at = cursor_position(&order, sessions);
        let last = order.len() - 1;
        let page = painted_height().saturating_sub(1).max(1);
        let at = match key {
            KeyCode::Char('j') | KeyCode::Down => (at + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => at.saturating_sub(1),
            KeyCode::PageDown => at.saturating_add(page).min(last),
            KeyCode::PageUp => at.saturating_sub(page),
            KeyCode::Home => 0,
            KeyCode::End => last,
            KeyCode::Enter => at,
            _ => return false,
        };
        let row = &sessions[order[at].1];
        set_selected_id_value(Some(row.id.clone()));
        if key == KeyCode::Enter {
            open_session(row);
        }
        return true;
    }
    let Body { stops, cursor, groups, open, .. } = body(&snap, ONE_COLUMN);
    if stops.is_empty() {
        return false;
    }
    let last = stops.len() - 1;
    let at = match key {
        KeyCode::Char('j') | KeyCode::Down => (cursor + 1).min(last),
        KeyCode::Char('k') | KeyCode::Up => cursor.saturating_sub(1),
        KeyCode::PageDown => cursor.saturating_add(page).min(last),
        KeyCode::PageUp => cursor.saturating_sub(page),
        KeyCode::Home => 0,
        KeyCode::End => last,
        KeyCode::Enter => cursor,
        _ => return false,
    };
    match stops[at].1 {
        Entry::Project(group) => {
            if let Some((project, _)) = groups.get(group) {
                set_selected_id_value(Some(project_key(project)));
                if key == KeyCode::Enter {
                    set_group_open(project, !open.get(group).copied().unwrap_or(true));
                }
            }
        }
        Entry::Session(index) => {
            if let Some(row) = snap.rows.get(index) {
                set_selected_id_value(Some(row.id.clone()));
                if key == KeyCode::Enter {
                    open_session(row);
                }
            }
        }
    }
    true
}

/// Ask the host to open `row`'s session, or say why it cannot be opened.
fn open_session(row: &SessionRow) {
    session_source::enqueue_panel_action(match row.path.clone() {
        Some(path) => PanelAction::OpenSession { id: row.id.clone(), path },
        None => PanelAction::Notice {
            message: "session has no disk journal".to_owned(),
        },
    });
}

/// Collapse flags for the current groups, from the project-keyed map:
/// unknown groups default open.
fn open_flags(groups: &[(String, Vec<usize>)]) -> Vec<bool> {
    let map = OPEN.with(|state| state.borrow().clone());
    groups
        .iter()
        .map(|(project, _)| map.get(project).copied().unwrap_or(true))
        .collect()
}

/// Persist one group's collapse state under its project key.
fn set_group_open(project: &str, is_open: bool) {
    OPEN.with(|state| {
        state.borrow_mut().insert(project.to_owned(), is_open);
    });
}

/// The index in `stops` of the selected id: a session's row id, or `project:<dir>` for a group header.
/// An id with no stop selects the first one, and one that no longer exists also clears the selection.
fn cursor_stop(
    stops: &[(usize, Entry)],
    sessions: &[SessionRow],
    groups: &[(String, Vec<usize>)],
) -> usize {
    let Some(id) = selected_id() else {
        return 0;
    };
    let found = stops.iter().position(|&(_, entry)| match entry {
        Entry::Session(index) => sessions.get(index).is_some_and(|row| row.id == id),
        Entry::Project(group) => groups.get(group).is_some_and(|(project, _)| project_key(project) == id),
    });
    if found.is_none()
        && !sessions.iter().any(|row| row.id == id)
        && !groups.iter().any(|(project, _)| project_key(project) == id)
    {
        set_selected_id_value(None);
    }
    found.unwrap_or(0)
}

/// Selection key for a group header; session rows use their own row id.
fn project_key(project: &str) -> String {
    format!("project:{project}")
}
