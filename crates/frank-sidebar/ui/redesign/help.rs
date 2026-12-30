//! The key list of a standalone redesign tab (`frank --tab`): its footer row and its `?` page, both read from one table.

use crate::panel_scroll::PanelScroll;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::{Clear, Widget};
use unicode_width::UnicodeWidthStr;

use crate::mock_design::{Row, Slot, paint as paint_row, section, with_docked_theme};

/// One key of a tab. `short` is its key and word on the footer; `None` keeps it on the page alone.
struct TabKey {
    key: &'static str,
    what: &'static str,
    short: Option<(&'static str, &'static str)>,
}

const fn both(key: &'static str, what: &'static str, short: &'static str, word: &'static str) -> TabKey {
    TabKey { key, what, short: Some((short, word)) }
}

const fn page_only(key: &'static str, what: &'static str) -> TabKey {
    TabKey { key, what, short: None }
}

/// The keys every standalone tab has.
const SHARED: &[TabKey] = &[both("?", "open or close this page", "?", "keys"), both("q, Ctrl+C", "quit", "q", "quit")];

const HOME: &[TabKey] = &[
    both("Up/Down, j/k", "move in the agent tree", "↑↓", "move"),
    both("Enter, Space", "open or close the selected row", "Enter", "fold"),
    both("s", "split: how much of the tab the tree takes", "s", "split"),
    page_only("PgUp/PgDn", "move ten rows"),
    page_only("Home/End, g/G", "go to the first or last row"),
    page_only("Left/Right, h/l", "close or open the selected row"),
    page_only("J/K", "scroll WAITING or QUEUE when longer than its box"),
    page_only("z", "fold or show settled rows"),
    page_only("a", "lift active rows to the top"),
    page_only("e", "open or close every batch"),
];

const AGENTS: &[TabKey] = &[
    both("Up/Down, j/k", "move in the agent tree", "↑↓", "move"),
    both("Enter, Space", "open or close the selected row", "Enter", "fold"),
    both("z", "fold or show settled rows", "z", "settled"),
    both("a", "lift active rows to the top", "a", "lift"),
    page_only("PgUp/PgDn", "move ten rows"),
    page_only("Home/End", "go to the first or last row"),
    page_only("Left/Right, h/l", "close or open the selected row"),
    page_only("e", "open or close every batch"),
    page_only("Alt+s", "show all or only active lanes"),
];

const SCROLLED: &[TabKey] = &[
    both("Up/Down, j/k", "scroll one row", "↑↓", "scroll"),
    PAGE,
    ENDS,
];

const CONFIG: &[TabKey] = &[
    both("Up/Down, j/k", "move the selection one row", "↑↓", "move"),
    both("Enter", "edit the value, then save it", "Enter", "edit"),
    page_only("Space", "flip an on/off setting"),
    both("/", "filter every section; Enter keeps the filter", "/", "filter"),
    both("d", "reset: remove the value from its file", "d", "reset"),
    page_only("Esc", "cancel an edit, or drop an open filter"),
    PAGE_MOVE,
    ENDS_MOVE,
    page_only("Down/j/PgDn", "past the last key: scroll on; Up/k/PgUp back"),
];

const ROLES: &[TabKey] = &[
    both("Up/Down, j/k", "move to another seat, or fallback", "↑↓", "move"),
    both("Left/Right", "choose the field", "←→", "field"),
    both("Enter", "edit the field, then save it", "Enter", "edit"),
    page_only("Esc", "cancel an edit"),
    page_only("J/K", "in fallback: move the entry down or up"),
    page_only("Delete", "in fallback: remove the entry"),
    PAGE_MOVE,
    ENDS_MOVE,
];

const SESSIONS: &[TabKey] = &[both("Up/Down, j/k", "move the selection", "↑↓", "move"), PAGE_MOVE, ENDS_MOVE];

const PAGE: TabKey = both("PgUp/PgDn", "scroll one page", "PgUp/PgDn", "page");
const ENDS: TabKey = page_only("Home/End", "go to the top or the end");
const PAGE_MOVE: TabKey = both("PgUp/PgDn", "move the selection one page", "PgUp/PgDn", "page");
const ENDS_MOVE: TabKey = page_only("Home/End", "move the selection to the first or last row");

/// The keys of the built-in tab `id` whose effect its redesign body draws in a standalone run. Work (`inbox`) draws
/// its folder and cursor and scrolls with them; Devices only scrolls: its body draws no cursor or folder.
fn own_keys(id: &str) -> &'static [TabKey] {
    match id {
        "home" => HOME,
        "agents" => AGENTS,
        "usage" | "theme" => SCROLLED,
        "settings" => CONFIG,
        "models" => ROLES,
        "sessions" => SESSIONS,
        "inbox" | "devices" => &[PAGE, ENDS],
        _ => &[],
    }
}

const SEP: &str = " · ";

/// What takes the keys, so the footer names the ones that work now.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KeysGoTo {
    Tab,
    Page,
    Text,
}

/// Paints the footer into `row`: the tab's own keys, then `? keys · q quit`. A narrow row drops the tab's own keys
/// from the last one back. An open page leaves only the shared keys working, and a text entry, which types `?` and
/// `q`, only its Enter and Esc.
pub fn paint_footer(buf: &mut Buffer, row: Rect, id: &str, keys: KeysGoTo) {
    let width = |(key, word): &(&str, &str)| key.width() + 1 + word.width();
    let shared: Vec<_> = match keys {
        KeysGoTo::Text => vec![("Enter", "done"), ("Esc", "cancel")],
        KeysGoTo::Tab | KeysGoTo::Page => SHARED.iter().filter_map(|entry| entry.short).collect(),
    };
    let mut used = shared.iter().map(width).sum::<usize>() + SEP.width() * shared.len().saturating_sub(1);
    let own = if keys == KeysGoTo::Tab { own_keys(id) } else { &[] };
    let items = own.iter().filter_map(|entry| entry.short).take_while(|item| {
        used += width(item) + SEP.width();
        used <= usize::from(row.width)
    });
    with_docked_theme(|th| {
        let faint = th.fg(Slot::Faint);
        let mut line = Row::new();
        for (index, (key, word)) in items.chain(shared.iter().copied()).enumerate() {
            if index > 0 {
                line = line.s(SEP, faint);
            }
            line = line.s(key, th.bold(Slot::Key)).s(format!(" {word}"), faint);
        }
        paint_row(buf, th, row, row.y, &line);
    });
}

/// Paints the key page over `area`: a header row, then two rows per key from the line `scroll` names. Returns the
/// line count and the rows they have, which the next scroll key clamps against.
pub fn paint_page(buf: &mut Buffer, area: Rect, id: &str, scroll: &mut PanelScroll) -> (usize, usize) {
    Clear.render(area, buf);
    if area.height == 0 {
        return (0, 0);
    }
    let viewport = usize::from(area.height - 1);
    let total = (own_keys(id).len() + SHARED.len()) * 2;
    scroll.clamp(total, viewport);
    with_docked_theme(|th| {
        paint_row(buf, th, area, area.y, &section(th, "KEYS", "? or Esc closes this"));
        let lines = own_keys(id).iter().chain(SHARED).flat_map(|entry| {
            [
                Row::new().s(format!(" {}", entry.key), th.bold(Slot::Key)),
                Row::new().sp(4).s(entry.what, th.fg(Slot::Body)),
            ]
        });
        for (y, line) in (area.y + 1..area.bottom()).zip(lines.skip(scroll.offset)) {
            paint_row(buf, th, area, y, &line);
        }
    });
    (total, viewport)
}
