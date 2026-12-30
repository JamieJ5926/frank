//! The docked Sessions body: the mock's Sessions layout, fed from the live session list. A value the session
//! row does not carry draws the mock's `-`. No mock sample rows are read on this path. The body scrolls to follow
//! the selected row, and records its painted height for the page keys.

use std::cell::{Cell, RefCell};
use std::time::{Duration, SystemTime};

use crate::panel_scroll::PanelScroll;
use crate::panel_data::session_bridge::{SessionActivity, SessionRow, SessionSnapshot};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

use crate::mock_design::{Row, Slot, Theme, fit, paint as paint_row, rfit, section, tokens_text, with_docked_theme};
use crate::ui::tabs::session_source;
use crate::ui::projects::project_label;
use crate::ui::tabs::agents::tab_project_colour_keys;
use crate::ui::tabs::sessions::{day_group, empty_note, is_active, repo_of, selected_id, SurfaceColours};

thread_local! {
    /// The Sessions body's scroll offset.
    static SCROLL: RefCell<PanelScroll> = RefCell::new(PanelScroll::default());
    /// The rows the Sessions body last painted into.
    static HEIGHT: Cell<usize> = const { Cell::new(0) };
}

/// The height of the body's last paint, zero before the first.
pub(crate) fn painted_height() -> usize {
    HEIGHT.get()
}

/// A session's section in the body, in drawing order.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Active,
    Idle,
    EarlierToday,
    Older,
}

impl Group {
    fn of(session: &SessionRow, now: SystemTime) -> Group {
        if session.activity.mid_turn() {
            Group::Active
        } else if is_active(session, now) {
            Group::Idle
        } else if day_group(session, now) == "Today" {
            Group::EarlierToday
        } else {
            Group::Older
        }
    }

    fn label(self) -> &'static str {
        match self {
            Group::Active => "active",
            Group::Idle => "idle",
            Group::EarlierToday => "earlier today",
            Group::Older => "older",
        }
    }

    fn mark(self) -> (&'static str, Slot) {
        match self {
            Group::Active => ("↓", Slot::StStream),
            Group::Idle => ("○", Slot::StIdle),
            Group::EarlierToday | Group::Older => ("✓", Slot::StDone),
        }
    }

    /// The age column: session length, time idle, local clock time or local date; `-` when unknown.
    fn age(self, session: &SessionRow, now: SystemTime) -> String {
        let local = |format: &str| {
            session.mtime.map(|mtime| chrono::DateTime::<chrono::Local>::from(mtime).format(format).to_string())
        };
        let age = match self {
            Group::Active => session.duration.map(short_duration),
            Group::Idle => session
                .mtime
                .and_then(|mtime| now.duration_since(mtime).ok())
                .map(|idle| format!("idle {}", short_duration(idle))),
            Group::EarlierToday => local("%H:%M"),
            Group::Older => local("%b %d"),
        };
        age.unwrap_or_else(|| "-".to_owned())
    }
}

fn short_duration(duration: Duration) -> String {
    let minutes = duration.as_secs() / 60;
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        format!("{}h{:02}m", minutes / 60, minutes % 60)
    } else {
        format!("{}d{:02}h", minutes / (24 * 60), minutes / 60 % 24)
    }
}

/// The session's project name: its registry name, else the last component of its project directory, `-` when it has none.
fn project_of(session: &SessionRow) -> String {
    let repo = repo_of(session);
    project_label(repo).unwrap_or_else(|| {
        repo.rsplit('/').next().filter(|project| !project.is_empty()).unwrap_or("-").to_owned()
    })
}

/// The session's title, `-` when it has none.
fn name_of(session: &SessionRow) -> &str {
    if session.title.is_empty() { "-" } else { session.title.as_str() }
}

/// The model without its provider and `claude-` prefixes, `-` when the session names none.
fn model_of(session: &SessionRow) -> &str {
    let model = session.model.rsplit('/').next().unwrap_or_default();
    Some(model.strip_prefix("claude-").unwrap_or(model)).filter(|model| !model.is_empty()).unwrap_or("-")
}

/// Splits `room` cells among columns that want more than it holds: the narrowest want is served first, and
/// none takes more than an even share of what is left, so what a short column does not need goes to the others.
fn shared(wants: [usize; 3], room: usize) -> [usize; 3] {
    let mut order = [0, 1, 2];
    order.sort_by_key(|&column| wants[column]);
    let mut widths = [0; 3];
    let mut left = room;
    for (served, column) in order.into_iter().enumerate() {
        widths[column] = wants[column].min(left / (3 - served));
        left -= widths[column];
    }
    widths
}

/// A row's state mark: the waiting mark while its turn is held, the failure mark when its last turn
/// failed, else its group's.
fn row_mark(session: &SessionRow, group: Group) -> (&'static str, Slot) {
    match session.activity {
        SessionActivity::Waiting => ("◔", Slot::StWait),
        SessionActivity::Failed => ("✗", Slot::StFail),
        SessionActivity::Quiet | SessionActivity::Working => group.mark(),
    }
}

/// The session rows as drawn, each with its group and its index into `sessions`: `Group`'s declaration order,
/// snapshot order within a group. The painted body and the keyboard cursor both walk this one list.
pub(crate) fn drawn_order(sessions: &[SessionRow], now: SystemTime) -> Vec<(Group, usize)> {
    let mut order: Vec<(Group, usize)> =
        sessions.iter().enumerate().map(|(index, session)| (Group::of(session, now), index)).collect();
    // Stable, so snapshot order holds within a group.
    order.sort_by_key(|&(group, _)| group as u8);
    order
}

/// The cursor's position in `order`: the selected session's row, else the first.
pub(crate) fn cursor_position(order: &[(Group, usize)], sessions: &[SessionRow]) -> usize {
    let selected = selected_id();
    order.iter().position(|&(_, index)| selected.as_deref() == Some(sessions[index].id.as_str())).unwrap_or(0)
}

/// Paints the Sessions body into `area`, scrolled so the selected row stays in view.
pub fn paint(frame: &mut Frame<'_>, area: Rect) {
    let snapshot = session_source::snapshot();
    let now = SystemTime::now();
    with_docked_theme(|th| {
        let (rows, selected) = body_rows(th, &snapshot, now, usize::from(area.width));
        let height = usize::from(area.height);
        HEIGHT.set(height);
        let offset = SCROLL.with(|state| {
            let mut state = state.borrow_mut();
            match selected {
                Some((first, row)) => {
                    state.keep_visible(first, rows.len(), height);
                    state.keep_visible(row, rows.len(), height);
                }
                None => state.clamp(rows.len(), height),
            }
            state.offset
        });
        let buf = frame.buffer_mut();
        for (line, row) in rows.iter().skip(offset).take(height).enumerate() {
            paint_row(buf, th, area, area.y + line as u16, row);
        }
    });
}

/// The body rows and, for a selected session, the first line to reveal and the row's own line.
fn body_rows(th: &Theme, snapshot: &SessionSnapshot, now: SystemTime, w: usize) -> (Vec<Row>, Option<(usize, usize)>) {
    let sessions: &[SessionRow] = &snapshot.rows;
    let keys = tab_project_colour_keys();
    let colours = SurfaceColours::new(&keys, sessions);
    let loaded = snapshot.loaded;
    let faint = th.fg(Slot::Faint);
    // Before the snapshot loads, or when the read failed with no rows to keep, counts draw `-` rather than
    // a false zero.
    let known = loaded && !(snapshot.read_failed && sessions.is_empty());
    let count = |n: usize| if known { n.to_string() } else { "-".to_owned() };
    let order = drawn_order(sessions, now);
    let size = |group: Group| order.iter().filter(|(of, _)| *of == group).count();
    // The keyboard cursor is the tabs body's selected id, so this body highlights the row the cursor is on.
    let cursor = cursor_position(&order, sessions);
    let today = sessions.iter().filter(|session| day_group(session, now) == "Today").count();
    // A waiting session stays in the active count; the header names it only when one waits.
    let held = sessions.iter().filter(|session| session.activity == SessionActivity::Waiting).count();
    let counts = [
        Some(format!("{} active", count(size(Group::Active)))),
        (held != 0).then(|| format!("{} waiting", count(held))),
        Some(format!("{} idle", count(size(Group::Idle)))),
        Some(format!("{} today", count(today))),
    ];
    let counts: Vec<String> = counts.into_iter().flatten().collect();
    let mut body = Vec::new();
    header(th, &mut body, &counts, w);
    if let Some(note) = empty_note(snapshot) {
        body.push(Row::new().s(format!(" {note}"), faint));
    }

    let wide = w >= 70;
    // `name_w` is the name's text; `project_w` and `model_w` include the space after their text.
    let (name_w, project_w, model_w) = if wide {
        // Each column wants its longest text and one space, out of what the 3 mark cells and the 16-cell tail
        // leave: at least 51 cells here.
        let wants = [
            sessions.iter().map(|session| name_of(session).width()).max().unwrap_or(0) + 1,
            sessions.iter().map(|session| project_of(session).width()).max().unwrap_or(0) + 1,
            sessions.iter().map(|session| model_of(session).width()).max().unwrap_or(0) + 1,
        ];
        let room = w - (3 + 16);
        // Short texts keep the columns at 23, 9 and 16 cells while every longer one still fits whole.
        let roomy = [wants[0].max(23), wants[1].max(9), wants[2].max(16)];
        let [name, project, model] = if roomy.iter().sum::<usize>() <= room { roomy } else { shared(wants, room) };
        (name - 1, project, model)
    } else {
        // Under 37 cells the project column would leave the name fewer than 8, so the project is left out.
        let project = if w < 37 { 0 } else { 9 };
        // The name takes what the 3 mark cells, its gap, the project and the 16-cell tail leave.
        (w.saturating_sub(3 + 1 + project + 16).min(17), project, 0)
    };
    // Every cell before the tail has a set width, so the tail is padded to the panel edge by that width.
    let left_w = 3 + name_w + 1 + project_w + model_w;
    let pad = w.saturating_sub(left_w + 9 + 7);
    let mut reveal = None;
    let mut drawn = None;
    for (position, &(group, index)) in order.iter().enumerate() {
        let session = &sessions[index];
        // The first session of a group also reveals its label; the first one drawn, the header too.
        let mut first = None;
        if drawn != Some(group) {
            first = Some(if drawn.is_none() { 0 } else { body.len() });
            drawn = Some(group);
            body.push(Row::new().s(format!(" {}", group.label()), faint));
        }
        let selected = position == cursor;
        let on = |style: Style| if selected { style.patch(th.bg(Slot::RowSel)) } else { style };
        if selected {
            reveal = Some((first.unwrap_or(body.len()), body.len()));
        }
        let (glyph, slot) = row_mark(session, group);
        let name = name_of(session);
        let project = project_of(session);
        let project_style = Style::default().fg(colours.colour(repo_of(session))).add_modifier(Modifier::BOLD);
        let model = model_of(session);
        let age = group.age(session, now);
        let mut line = Row::new()
            .s(format!("{}{glyph} ", if selected { '›' } else { ' ' }), on(th.fg(slot)))
            .s(format!("{} ", fit(name, name_w)), on(th.fg(Slot::Value)));
        if wide {
            // A cut project or model keeps one space before the next cell.
            line = line
                .s(format!("{} ", fit(&project, project_w - 1)), on(project_style))
                .s(format!("{} ", fit(model, model_w - 1)), on(th.fg(Slot::Label)));
        } else {
            line = line.s(fit(&project, project_w), on(project_style));
        }
        let tokens = tokens_text(session.tokens);
        let tail = Row::new().s(rfit(&age, 9), on(th.fg(Slot::Label))).s(rfit(&tokens, 7), on(th.fg(Slot::Body)));
        body.push(line.s(" ".repeat(pad), on(Style::default())).join(tail));
    }
    body.push(Row::new());
    (body, reveal)
}

/// The SESSIONS rule with the counts beside it, or on their own lines under it when `w` cells cannot hold both.
fn header(th: &Theme, body: &mut Vec<Row>, counts: &[String], w: usize) {
    let title = "Sessions".to_uppercase();
    let summary = counts.join(" · ");
    // Two cells part the title from the summary.
    if title.width() + 2 + summary.width() <= w {
        body.push(section(th, &title, &summary));
        return;
    }
    body.push(section(th, &title, ""));
    let label = th.fg(Slot::Label);
    let mut line = String::new();
    for count in counts {
        if !line.is_empty() && line.width() + " · ".width() + count.width() > w {
            body.push(Row::new().s(std::mem::take(&mut line), label));
        }
        line.push_str(if line.is_empty() { " " } else { " · " });
        line.push_str(count);
    }
    body.push(Row::new().s(line, label));
}
