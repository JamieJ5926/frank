//! The docked Work body: the mock's Work layout, fed from the selected inbox folder, the Units board and the Todos
//! snapshot. A value the store does not carry draws the mock's `-`. No fixture const is read on this path.

use std::cell::Cell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, SystemTime};

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use unicode_width::UnicodeWidthStr;

use crate::irc_relay::IrcRelay;
use crate::mock_design::{Row, Slot, Theme, clip, fit, paint as paint_row, rfit, section, with_docked_theme};
use crate::ui::orch::OrchStore;
use crate::ui::tabs::home::{self, HomeLand};
use crate::ui::tabs::inbox::{self, SelectedFolder};
use crate::ui::tabs::irc::message_line;
use crate::ui::tabs::ask_live;
use crate::ui::tabs::todos::{self, todo_live};
use crate::ui::tabs::units_sections::{self, Board, UnitLine};

thread_local! {
    /// The rows the Work body last painted into.
    static HEIGHT: Cell<usize> = const { Cell::new(0) };
}

/// The height of the body's last paint, zero before the first.
pub(crate) fn painted_height() -> usize {
    HEIGHT.get()
}

/// Paints the Work body into `area`, from its top row down. An open reading view takes the whole of `area` in
/// its place, as does an open lane view with `panel.inboxMobile` on.
pub fn paint(frame: &mut Frame<'_>, area: Rect) {
    // The Work list draws no option rows, so no digit may answer one. The reading view records its own.
    inbox::drew_no_options();
    // Read once per paint: the call clones the list.
    let messages = crate::irc_rows::irc_rows();
    inbox::list_irc_lines(&messages);
    // One full-width view at a time, as the classic Inbox tab draws it on the mobile layout.
    if (crate::inbox_mobile() || inbox::reading_view_shown()) && inbox::render_opened(frame, area) {
        return;
    }
    let store = OrchStore::cached();
    let units = units_sections::unit_lines(&store.board, SystemTime::now());
    let snapshot = todo_live::snapshot();
    let asks = ask_live::snapshot();
    let open = todos::open_folds();
    let width = usize::from(area.width);
    let relays: HashMap<&str, &IrcRelay> =
        messages.iter().filter_map(|row| row.irc.as_ref()).map(|relay| (relay.id.as_str(), relay)).collect();
    with_docked_theme(|th| {
        let mut body = Body::default();
        // The selected folder's name, and the cursor and its row count when the cursor is on a row.
        let (name, selected) = inbox::with_selected_folder(|folder| {
            folder_block(th, width, folder, &relays, &mut body);
            (folder.name, folder.cursor.map(|cursor| (cursor, folder.rows.len() + folder.lines.len())))
        });
        body.push(Line::AfterFolder, Row::new());
        units_block(th, width, &store.board, &units, &mut body);
        body.push(Line::AfterUnits, Row::new());
        todos_block(th, width, &snapshot.phases, &open, &mut body);
        body.push(Line::AfterTodos, Row::new());
        asks_block(th, width, &asks, &mut body);
        let height = usize::from(area.height);
        HEIGHT.set(height);
        let base = scroll_offset(body.rows.len(), height, selected);
        // A page scroll starts with the cursor on the last row, or an empty folder, and runs to the page's end.
        let at_end = selected.is_none_or(|(cursor, count)| cursor + 1 >= count);
        let reach = body.rows.len().saturating_sub(height) - base;
        // The header is line 0, so row `n` is line `n + 1`.
        let selected_line = selected.map(|(cursor, _)| cursor + 1);
        let cursor_end = selected_line.map_or(0, |line| (line + 1).saturating_sub(base));
        let offset = base + inbox::page_scroll(name, base, body.keys, height, reach, at_end, cursor_end);
        let buf = frame.buffer_mut();
        for (line, row) in body.rows.iter().enumerate().skip(offset).take(height) {
            let y = area.y + (line - offset) as u16;
            paint_row(buf, th, area, y, row);
            if selected_line == Some(line)
                && let Some(colour) = th.fg(Slot::SelBg).fg
            {
                buf.set_style(Rect::new(area.x, y, area.width, 1), Style::default().bg(colour));
            }
        }
    });
}

/// The first body line the cursor asks for, from the selected folder's cursor and row count, before any page scroll.
/// It moves down in proportion to the cursor, by at most one line per row, and the selected line stays on screen.
fn scroll_offset(total: usize, height: usize, cursor: Option<(usize, usize)>) -> usize {
    let Some((cursor, count)) = cursor else {
        return 0;
    };
    let limit = total.saturating_sub(height);
    let furthest = limit.min(count);
    let selected_line = cursor.saturating_add(1);
    let share = furthest.saturating_mul(cursor) / count.saturating_sub(1).max(1);
    share.max(selected_line.saturating_add(1).saturating_sub(height)).min(limit)
}

/// What a body line shows, so the next paint can find it again. A variant holds nothing that changes while the line
/// stays the same line.
#[derive(Hash)]
enum Line<'a> {
    FolderHeader,
    FolderEmpty,
    /// A folder row's item, session entry or hub message id.
    FolderRow(Option<&'a str>),
    /// An IRC line's hub message id.
    Irc(Option<&'a str>),
    AfterFolder,
    UnitsHeader,
    /// The load error or `-` of an empty board.
    UnitsEmpty,
    /// A unit's name and stage label. The state is part of the identity because a line that changes state moves on
    /// its own.
    Unit(&'a str, &'a str),
    AfterUnits,
    TodosHeader,
    /// A task's phase name, text and status. The state is part of the identity because a line that changes state
    /// moves on its own.
    Task(&'a str, &'a str, &'a str),
    TodosEmpty,
    AfterTodos,
    AsksHeader,
    /// An ask's phase and text. The phase is part of the identity because a line that changes state moves on
    /// its own.
    Ask(&'a str, &'a str),
    AsksEmpty,
}

/// The body's rows and, line for line, the identity of each.
#[derive(Default)]
struct Body {
    rows: Vec<Row>,
    keys: Vec<u64>,
}

impl Body {
    fn push(&mut self, key: Line<'_>, row: Row) {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        self.keys.push(hasher.finish());
        self.rows.push(row);
    }
}

/// The selected folder's rows and `#` lines. `relays` holds the IRC messages by id: a mail row's own body is an
/// excerpt, so its headline is made from the whole text there, while the message is still in those rows.
fn folder_block(
    th: &Theme,
    w: usize,
    folder: &SelectedFolder<'_>,
    relays: &HashMap<&str, &IrcRelay>,
    body: &mut Body,
) {
    let title = folder.name.to_uppercase();
    // `section` puts 2 spaces after the title.
    let summary = folder_summary(folder, w.saturating_sub(title.width() + 2));
    body.push(Line::FolderHeader, section(th, &title, &summary));
    if folder.rows.is_empty() && folder.lines.is_empty() {
        body.push(Line::FolderEmpty, Row::new().s("-", th.fg(Slot::Faint)));
    }
    // Needs you keeps 6 cells; the other folders fit their widest time and a space.
    let time_w = if folder.needs_you {
        6
    } else {
        folder.rows.iter().map(|row| row.time.width() + 1).max().unwrap_or(0).max(6)
    };
    let mark = |index: usize| if folder.cursor == Some(index) { "›" } else { " " };
    // The mark and the glyph take 3 cells before the time; the sender and the subject share the rest.
    let room = w.saturating_sub(3 + time_w);
    // The widest sender or channel and a space, at most a third of the room and at least 12 cells.
    let senders = folder.rows.iter().map(|row| row.sender.width()).chain(folder.lines.iter().map(|line| line.channel.width()));
    let sender_w = (senders.max().unwrap_or(0) + 1).min(room / 3).max(12);
    let text_w = room.saturating_sub(sender_w);
    for (index, row) in folder.rows.iter().enumerate() {
        let slot = if row.urgent { Slot::StFail } else { Slot::Body };
        // A reply's glyph is the cursor mark's `›`, so only Replies rows, which carry an entry, leave it blank.
        let glyph = if row.entry.is_some() { ' ' } else { row.glyph };
        let id = row.item.as_deref().or(row.entry.as_deref()).or(row.mail.as_deref());
        let subject = match row.mail.as_deref() {
            Some(mail) => match relays.get(mail) {
                Some(relay) => message_line(&inbox::relay_text(relay), text_w),
                None => message_line(&row.pane.body, text_w),
            },
            None => clip(&row.subject, text_w),
        };
        body.push(
            Line::FolderRow(id),
            Row::new()
                .s(mark(index), th.bold(Slot::SelFg))
                .s(format!("{glyph} "), th.bold(slot))
                .s(fit(&row.time, time_w), th.fg(Slot::Faint))
                .s(spaced(&row.sender, sender_w), th.fg(Slot::Value))
                .s(subject, th.fg(slot)),
        );
    }
    // After every folder row, where the cursor counts them.
    for (index, line) in folder.lines.iter().enumerate() {
        let sender = clip(&format!("{}: ", line.row.sender), text_w);
        let text = message_line(&line.row.pane.body, text_w.saturating_sub(sender.width()));
        body.push(
            Line::Irc(line.row.mail.as_deref()),
            Row::new()
                .s(mark(folder.rows.len() + index), th.bold(Slot::SelFg))
                .s("# ", th.bold(Slot::Body))
                .s(fit(&line.row.time, time_w), th.fg(Slot::Faint))
                .s(spaced(&line.channel, sender_w), th.fg(Slot::Value))
                .s(sender + &text, th.fg(Slot::Body)),
        );
    }
}

/// `text` in a column of `w` cells. A cut text keeps one space before the next cell.
fn spaced(text: &str, w: usize) -> String {
    fit(&clip(text, w.saturating_sub(1)), w)
}

/// The folder header's text after its name: the count, then the other folders and the keys that reach them. The
/// widest form that fits `room` cells is used whole.
fn folder_summary(folder: &SelectedFolder<'_>, room: usize) -> String {
    let others = format!("←→ {}", folder.others.join(" · "));
    let fits = |text: &String| text.width() <= room;
    let counted = if folder.needs_you {
        // The folder holds only the inbox items a person must answer.
        let answer = folder.rows.iter().filter(|row| row.item.is_some()).count();
        format!("{answer} to answer  {others}")
    } else {
        format!("{}  {others}", folder.count)
    };
    [counted, others].into_iter().find(fits).unwrap_or_else(|| "←→ folders".to_owned())
}

fn units_block(th: &Theme, w: usize, board: &Board, units: &[UnitLine<'_>], body: &mut Body) {
    if units.is_empty() {
        // A failed load must not read as an empty board.
        match board.load_error.as_deref() {
            Some(error) => {
                body.push(Line::UnitsHeader, section(th, "UNITS", "error"));
                body.push(Line::UnitsEmpty, Row::new().s(clip(error, w), th.fg(Slot::StFail)));
            }
            None => {
                body.push(Line::UnitsHeader, section(th, "UNITS", "-"));
                body.push(Line::UnitsEmpty, Row::new().s("-", th.fg(Slot::Faint)));
            }
        }
        return;
    }
    let (mut open, mut gating, mut queued, mut red) = (0, 0, 0, 0);
    // The header counts the places the rows draw, so it is filled in after them.
    let header = body.rows.len();
    body.push(Line::UnitsHeader, Row::new());
    let label_w = if w >= 60 { 18 } else { 15 };
    // The 5-cell bar and its ` N/5 `.
    let bar_w = if w >= 72 { 10 } else { 0 };
    // The indent, glyph and spaces, the bar, the stage, the land place and the age; the unit and the lane share the
    // rest, and the lane and age sit flush right.
    let free = w.saturating_sub(3 + bar_w + label_w + 8 + 6);
    // The widest lane and a space before it.
    let lane_w = if w >= 88 {
        let widest = units.iter().map(|line| line.lane.unwrap_or("-").width()).max().unwrap_or(0);
        (widest + 1).min(free.saturating_sub(13))
    } else {
        0
    };
    // The widest unit and a space, in what the lane leaves, and at least 13 cells.
    let widest = units.iter().map(|line| line.unit.width()).max().unwrap_or(0);
    let name_w = (widest + 1).min(free.saturating_sub(lane_w)).max(13);
    let heads = home::live_data().and_then(|data| data.land_heads).unwrap_or_default();
    for line in units {
        let place = land_place(board, line, &heads);
        open += usize::from(line.label != "landed");
        gating += usize::from(line.label == "gating");
        queued += usize::from(line.label == "ready" || (line.label != "landed" && place.is_some()));
        red += usize::from(line.state == "fail");
        let (glyph, slot) = match line.state {
            "run" => ("↓", Slot::StStream),
            "wait" => ("◔", Slot::StWait),
            "gate" => ("◉", Slot::StGate),
            "done" => ("✓", Slot::StDone),
            "fail" => ("✗", Slot::StFail),
            // "queue", the Units tab's last state.
            _ => ("·", Slot::StQueue),
        };
        let mut row = Row::new().s(format!(" {glyph} "), th.fg(slot)).s(spaced(line.unit, name_w), th.fg(Slot::Value));
        // The feed records no gate step count.
        if bar_w > 0 {
            row = row.s(fit("-", bar_w), th.fg(Slot::Label));
        }
        let lane = if w >= 88 { clip(line.lane.unwrap_or("-"), lane_w.saturating_sub(1)) } else { String::new() };
        let gap = free.saturating_sub(name_w + lane.width());
        let place = place.map_or_else(|| "-".to_owned(), |n| format!("land #{n}"));
        row = row
            .s(fit(stage_word(line.label), label_w), th.fg(slot))
            .s(fit(&place, 8), th.fg(Slot::StGate))
            .sp(gap)
            .s(lane, th.fg(Slot::Faint));
        body.push(Line::Unit(line.unit, line.label), row.s(rfit(&unit_age(board, line), 6), th.fg(Slot::Label)));
    }
    body.rows[header] = section(th, "UNITS", &format!("{open} open · {gating} gating · {queued} queued to land · {red} red"));
}

/// A unit's place among the land heads the Home tab's QUEUE lists: the first head with the unit's commit, else the
/// first head of the claimant lane's branch unless the unit has landed, else the only head with its exact name. A
/// head with another commit than the unit's matches neither of the last two.
fn land_place(board: &Board, line: &UnitLine<'_>, heads: &[HomeLand]) -> Option<u32> {
    let unit = line.unit;
    // A board task's name is `<id> <title>`, and its head is that id, not a commit.
    let head = board
        .stages
        .iter()
        .find(|status| status.unit == unit && !unit.contains(' '))
        .and_then(|status| status.head.as_deref())
        .filter(|head| is_sha(head));
    if let Some(head) = head
        && let Some(land) = heads
            .iter()
            .find(|land| is_sha(&land.sha) && (head.starts_with(&land.sha) || land.sha.starts_with(head)))
    {
        return Some(land.position);
    }
    // Two different commits are two different heads, whoever claimed or named them; the sha match above found none.
    let differs = |land: &HomeLand| head.is_some() && is_sha(&land.sha);
    if let Some(lane) = line.lane
        && line.label != "landed"
        && let Some(land) = heads.iter().find(|land| land.unit_lane.as_deref() == Some(lane) && !differs(land))
    {
        return Some(land.position);
    }
    let mut named = heads.iter().filter(|land| land.unit == unit && land.unit != "-");
    let land = named.next()?;
    (named.next().is_none() && !differs(land)).then_some(land.position)
}

/// Whether `text` is a commit sha, short or full.
fn is_sha(text: &str) -> bool {
    text.len() >= 7 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A unit row's stage in the mock's words. The Units tab keeps its own labels.
fn stage_word(label: &'static str) -> &'static str {
    match label {
        "running" => "in progress",
        "ready" => "queued to land",
        _ => label,
    }
}

/// A unit row's age: the time since the stage began, else the length a waiting or gating stage carries, which the
/// Units tab's detail ends with (`slot 2m10s`).
fn unit_age(board: &Board, line: &UnitLine<'_>) -> String {
    if line.age.is_none() && matches!(line.label, "waiting" | "gating") {
        let detail = board.stages.iter().find(|status| status.unit == line.unit).and_then(|status| status.stage.detail());
        if let Some((_, length)) = detail.as_deref().and_then(|detail| detail.rsplit_once(' ')) {
            return length.to_owned();
        }
    }
    age_text(line.age)
}

/// A stage's age in the mock's form: `41s`, `12m`, `1h10`. `-` where the store records none.
fn age_text(age: Option<Duration>) -> String {
    let Some(age) = age else {
        return "-".to_owned();
    };
    let secs = age.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h{:02}", secs / 3600, secs % 3600 / 60)
    }
}

fn todos_block(th: &Theme, w: usize, phases: &[todo_live::Phase], open: &[bool], body: &mut Body) {
    let total: usize = phases.iter().map(|phase| phase.items.len()).sum();
    let done = phases.iter().flat_map(|phase| &phase.items).filter(|item| item.status == "done").count();
    let blocked = phases.iter().flat_map(|phase| &phase.items).filter(|item| item.status == "blocked").count();
    let summary = match (total, blocked) {
        (0, _) => "-".to_owned(),
        (_, 0) => format!("this chat · {done} of {total} done"),
        _ => format!("this chat · {done} of {total} done · {blocked} blocked"),
    };
    body.push(Line::TodosHeader, section(th, "TODOS", &summary));
    let mut any = false;
    for row in todos::rows(phases, open) {
        if let todos::Row::Task(pi, ti) = row {
            any = true;
            let (phase, item) = (&phases[pi], &phases[pi].items[ti]);
            body.push(Line::Task(&phase.name, &item.text, &item.status), task_row(th, w, item));
        }
    }
    if !any {
        body.push(Line::TodosEmpty, Row::new().s("-", th.fg(Slot::Faint)));
    }
}

fn asks_block(th: &Theme, w: usize, asks: &[ask_live::Ask], body: &mut Body) {
    // How many asks of each phase are live, so `open` is the count of asks that run by themselves.
    let parts: Vec<String> = ["open", "waiting", "paused"]
        .into_iter()
        .filter_map(|phase| {
            let count = asks.iter().filter(|ask| ask.phase == phase).count();
            (count > 0).then(|| format!("{count} {phase}"))
        })
        .collect();
    let summary = if parts.is_empty() { "-".to_owned() } else { parts.join(" · ") };
    body.push(Line::AsksHeader, section(th, "ASKS", &summary));
    if asks.is_empty() {
        body.push(Line::AsksEmpty, Row::new().s("-", th.fg(Slot::Faint)));
        return;
    }
    // Newest first: the ask that runs first is at the top.
    for ask in asks.iter().rev() {
        let (glyph, slot) = match ask.phase.as_str() {
            "waiting" => ("?", Slot::StStall),
            "paused" => ("‖", Slot::StFail),
            _ => ("▸", Slot::StStream),
        };
        let lead = match &ask.chat {
            Some(chat) => format!("{chat} · {}", ask.phase),
            None => ask.phase.clone(),
        };
        let mut text = format!("{lead} · {}", ask.text);
        if ask.times_asked > 1 {
            text.push_str(&format!(" (asked {}×)", ask.times_asked));
        }
        body.push(
            Line::Ask(&ask.phase, &ask.text),
            Row::new()
                .s(format!(" {glyph} "), th.fg(slot))
                .s(clip(&text, w.saturating_sub(3)), th.fg(Slot::Body)),
        );
    }
}

fn task_row(th: &Theme, w: usize, item: &todo_live::Item) -> Row {
    let (glyph, slot) = match item.status.as_str() {
        "done" => ("✓", Slot::StDone),
        "in_progress" => ("▸", Slot::StStream),
        "blocked" => ("✗", Slot::StFail),
        "partial" => ("◐", Slot::StStall),
        // "removed" and a queued task both draw the queue dot.
        _ => ("·", Slot::StQueue),
    };
    let text = match (item.status.as_str(), &item.reason) {
        ("blocked", Some(reason)) => format!("{} ({reason})", item.text),
        _ => item.text.clone(),
    };
    let body_slot = if item.status == "done" { Slot::Faint } else { Slot::Body };
    Row::new()
        .s(format!(" {glyph} "), th.fg(slot))
        .s(clip(&text, w.saturating_sub(3)), th.fg(body_slot))
}
