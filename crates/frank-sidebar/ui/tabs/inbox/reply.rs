//! The reply boxes of the Inbox reading pane. The lane's mail box is drawn only: Enter on a lane row
//! opens the lane's open-lane view, and that view owns the composer. The redesign's Work page hosts no lane
//! view, so it draws no lane box. The one-line reply to a question is typed here: `r` opens it, its keys type
//! into it, Enter answers the item, Esc cancels.

use std::sync::Mutex;

use crossterm::event::KeyCode;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::{DIM_TEXT, INPUT, InboxRow};
use crate::ui::{kit, lane_detail};

/// The reply box: the item it answers and the text typed so far.
struct Reply {
    item: String,
    text: String,
}

static REPLY: Mutex<Option<Reply>> = Mutex::new(None);

/// The item the last sent reply answered. The Inbox moves to its row once a feed draws it outside Needs you.
static FOLLOW: Mutex<Option<String>> = Mutex::new(None);

/// The 3-row composer box for `lane`: `message <lane>` on the top rule, and inside it the text typed so
/// far, its end where the typing is, or the placeholder `> type to message this lane` while none is.
/// Each row is `width` cells; a narrow box clips.
pub fn box_lines(lane: &str, text: &str, width: usize) -> Vec<Line<'static>> {
    let inner = width.saturating_sub(2);
    let label = kit::clip(&format!("message {lane}"), inner.saturating_sub(3));
    let label = label.trim_end();
    let fill = inner.saturating_sub(3 + kit::cell_width(label));
    let (body, body_style) = if text.is_empty() {
        (kit::clip("> type to message this lane", inner.saturating_sub(1)), DIM_TEXT)
    } else {
        (format!("> {}▏", tail(text, inner.saturating_sub(4))), INPUT)
    };
    let pad = inner.saturating_sub(1 + kit::cell_width(&body));
    let rows = [
        (format!("╭─ {label} {}╮", "─".repeat(fill)), DIM_TEXT),
        (format!("│ {body}{}│", " ".repeat(pad)), body_style),
        (format!("╰{}╯", "─".repeat(inner)), DIM_TEXT),
    ];
    rows.into_iter()
        .map(|(row, style)| Line::from(Span::styled(kit::clip(&row, width), style)))
        .collect()
}

/// Enter on a row that names a lane: opens that lane's open-lane view. Says whether it took the key.
pub fn open_lane(row: &InboxRow) -> bool {
    let Some(lane) = row.lane.as_deref() else {
        return false;
    };
    lane_detail::open(lane);
    true
}

/// `r` on a row that takes free text opens the reply box on its item. Says whether it took the key.
pub fn open(row: &InboxRow) -> bool {
    let Some(item) = row.item.as_ref().filter(|_| row.free_text) else {
        return false;
    };
    *super::lock(&REPLY) = Some(Reply { item: item.clone(), text: String::new() });
    *super::lock(&FOLLOW) = None;
    true
}

/// The item of the last sent reply, while the Inbox has not yet moved to its row.
pub fn follow() -> Option<String> {
    super::lock(&FOLLOW).clone()
}

pub fn settle_follow() {
    *super::lock(&FOLLOW) = None;
}

pub fn is_open() -> bool {
    super::lock(&REPLY).is_some()
}

pub fn close() {
    *super::lock(&REPLY) = None;
}

/// The box stays open only while the cursor row is the item it answers.
pub fn keep_for(item: Option<&str>) {
    let mut reply = super::lock(&REPLY);
    if reply.as_ref().is_some_and(|open| Some(open.item.as_str()) != item) {
        *reply = None;
    }
}

/// The text typed into the box, when the box answers `row`.
pub fn typed_for(row: &InboxRow) -> Option<String> {
    let reply = super::lock(&REPLY);
    let open = reply.as_ref()?;
    (row.item.as_deref() == Some(open.item.as_str())).then(|| open.text.clone())
}

/// A key for the open box. Enter returns the item and its text when there is text to send, and closes
/// the box; Esc cancels it. Other keys edit the text.
pub fn key(code: KeyCode) -> Option<(String, String)> {
    let mut reply = super::lock(&REPLY);
    match code {
        KeyCode::Esc => *reply = None,
        KeyCode::Enter => {
            if reply.as_ref().is_some_and(|open| !open.text.trim().is_empty()) {
                return reply.take().map(|open| {
                    *super::lock(&FOLLOW) = Some(open.item.clone());
                    (open.item, open.text)
                });
            }
        }
        KeyCode::Backspace => {
            if let Some(open) = reply.as_mut() {
                open.text.pop();
            }
        }
        KeyCode::Char(c) => {
            if let Some(open) = reply.as_mut() {
                open.text.push(c);
            }
        }
        _ => {}
    }
    None
}

/// The one-line reply box at the foot of the reading pane: the `reply ›` prompt, the text and the
/// cursor. A text too long for the line shows its end, where the typing is.
pub fn reply_line(text: &str, width: usize) -> Line<'static> {
    const PROMPT: &str = "reply › ";
    let room = width.saturating_sub(kit::cell_width(PROMPT) + 1);
    Line::from(vec![
        Span::styled(PROMPT, Style::default().fg(INPUT)),
        Span::styled(format!("{}▏", tail(text, room)), Style::default().fg(INPUT)),
    ])
}

/// The end of `text` that fits `room` cells: where the typing is.
fn tail(text: &str, room: usize) -> &str {
    let mut from = 0;
    while from < text.len() && kit::cell_width(&text[from..]) > room {
        from += text[from..].chars().next().map_or(1, char::len_utf8);
    }
    &text[from..]
}
