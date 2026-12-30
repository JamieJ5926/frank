//! The Inbox tab: the decision inbox's open items, one row per item and a detail row under it
//! (an earlier issue, layer 3). The digit keys answer from this tab; see `panel_key` in frank-chat.
//! The answerable items come first, then the reports, each with its unit's outcome and missing parts.

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

use frank_settings::panel::PanelTab;
use frank_tui_chat::chat::PanelLook;
use frank_panel_wire::{InboxLine, InboxView};
use ratatui::text::Line;

use crate::{TabDef, TabSource, Title, duration, empty_rows, joined, panel_row};

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Inbox.id()),
    title: Title::Themed(title),
    rows,
};

// The strip title. Fixed text: no `chat_look.rs` theme key names the inbox tab yet.
fn title(_look: &PanelLook) -> String {
    "Inbox".to_owned()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let TabSource {
        document,
        look,
        top,
        ..
    } = *source;
    match document.inbox.as_ref() {
        // Two rows per item, so `top / 2` is the item at the top: the HUD's inbox cursor.
        Some(inbox) if !inbox.items.is_empty() => item_rows(look, inbox, top / 2),
        _ => empty_rows(look, &look.theme.panel_empty),
    }
}

fn item_rows(look: &PanelLook, inbox: &InboxView, cursor: usize) -> Vec<Line<'static>> {
    let now = now_ms();
    lines(inbox, now, cursor)
        .iter()
        .enumerate()
        .flat_map(|(index, (head, detail))| {
            [
                panel_row(look, &(index + 1).to_string(), head),
                panel_row(look, "", detail),
            ]
        })
        .collect()
}

/// Each open item as its (head, detail) text, the rows `item_rows` draws: the answerable items, then the reports.
/// The detail carries the digit options only for the answerable one at `cursor`, or the last answerable one when
/// `cursor` is past it.
pub fn lines(inbox: &InboxView, now_ms: u64, cursor: usize) -> Vec<(String, String)> {
    let (asks, reports): (Vec<&InboxLine>, Vec<&InboxLine>) =
        inbox.items.iter().partition(|item| item.answerable());
    let cursor = cursor.min(asks.len().saturating_sub(1));
    let asks = asks
        .into_iter()
        .enumerate()
        .map(|(index, item)| (head_text(item), detail_text(item, now_ms, index == cursor)));
    let reports = reports
        .into_iter()
        .map(|item| (head_text(item), report_text(item, now_ms)));
    asks.chain(reports).collect()
}

/// `READY 1d1c6ce47 · review FAIL · missing: gate result`: a unit's outcome and the parts nobody recorded. An item
/// with no unit keeps its deadline.
fn report_text(item: &InboxLine, now: u64) -> String {
    let Some(unit) = &item.unit else {
        return detail_text(item, now, false);
    };
    let outcome = unit.outcome_line();
    match unit.missing_line(&item.body) {
        Some(missing) if outcome.is_empty() => missing,
        Some(missing) => format!("{outcome} · {missing}"),
        None => outcome,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// `[urgent] <kind>  <title>`, the urgent tag only when the item is urgent.
fn head_text(item: &InboxLine) -> String {
    joined([
        item.urgent.then_some("[urgent]"),
        Some(item.kind.as_str()),
        Some(item.title.as_str()),
    ])
}

/// `1 yes  2 no  default: yes  4:59 left`: the default, then the time left to the deadline (`due`
/// once it has passed). Only the cursor item (`digits`) lists each option with its digit: the digit
/// keys answer that item alone.
fn detail_text(item: &InboxLine, now: u64, digits: bool) -> String {
    let options = if digits {
        item.options
            .iter()
            .enumerate()
            .map(|(index, label)| format!("{} {label}", index + 1))
            .collect::<Vec<_>>()
            .join("  ")
    } else {
        String::new()
    };
    let default = item
        .default_option
        .as_deref()
        .map(|label| format!("default: {label}"));
    let left = match item.decide_by_ms.checked_sub(now) {
        Some(ms) if ms > 0 => format!("{} left", duration(ms)),
        _ => "due".to_owned(),
    };
    joined([
        (!options.is_empty()).then_some(options.as_str()),
        default.as_deref(),
        Some(left.as_str()),
    ])
}
