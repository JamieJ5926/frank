//! The strip above the input that holds each `task` card with a running child.

use ratatui::{
    style::{Color, Style},
    text::Line,
};

use frank_fmt::text::fill;

use super::super::Look;
use super::super::model::{CardBody, Entry, LaneRow, LaneStatus, ToolStatus};
use super::super::rules_draw::card_rows;
use super::super::transcript::{GapKind, gap_rows};

/// A child of this chat that has not settled, as the chat's roster names it.
#[derive(Clone, Copy)]
pub struct LiveChild<'a> {
    pub id: &'a str,
    pub lane: Option<&'a str>,
    pub name: Option<&'a str>,
}

/// The entries of the cards that show a running child, one card for each child, in transcript order.
///
/// The roster says which children run. Card rows alone are not enough: a resumed chat replays the
/// snapshot of a card whose children finished later, and only the roster was settled.
///
/// A [`taken_over`] child is listed by its newer card alone: an older card that also shows it has
/// stopped updating, so it is not pinned for another child either.
pub fn cards_of(entries: &[Entry], children: &[LiveChild<'_>]) -> Vec<usize> {
    let mut cards: Vec<usize> = children
        .iter()
        .filter_map(|child| card_of(entries, child))
        .collect();
    for child in children {
        if let Some(lane) = taken_over(child)
            && let Some(pin) = card_of(entries, child)
        {
            cards.retain(|&at| at == pin || !shows(&entries[at], &|row| row.id == lane));
        }
    }
    cards.sort_unstable();
    cards.dedup();
    cards
}

/// The lane of a child that a process which never spawned it now reports, as after a daemon restart:
/// its `task wait` record carries the lane and no name. No card from the spawn gets updates then.
fn taken_over<'a>(child: &LiveChild<'a>) -> Option<&'a str> {
    child.lane.filter(|_| child.name.is_none())
}

/// Whether `entry` is a pending `task` card with a running row that `matches`.
fn shows(entry: &Entry, matches: &dyn Fn(&LaneRow) -> bool) -> bool {
    match entry {
        Entry::Tool(card) if card.status == ToolStatus::Pending => match &card.body {
            CardBody::Lanes(rows) => rows
                .iter()
                .any(|row| row.status == LaneStatus::Running && matches(row)),
            _ => false,
        },
        _ => false,
    }
}

/// The one card `child` is drawn in, among the pending `task` cards with a running row for it.
///
/// A row is keyed by the child's lane, else by its child id. A spawn card and a later `task wait`
/// card on the same child key it alike, so the oldest match is the spawn card, and the newest one is
/// taken only for a [`taken_over`] child. A settled card is not pending, so a child with no pending
/// spawn card is drawn in its wait card.
///
/// An older daemon's wait rows carry no lane, and they drop the lane from the roster too. The name
/// finds the spawn card then, the newest one, since a name can be used again.
fn card_of(entries: &[Entry], child: &LiveChild<'_>) -> Option<usize> {
    let oldest = |id: &str| {
        entries
            .iter()
            .position(|entry| shows(entry, &|row| row.id == id))
    };
    taken_over(child)
        .and_then(|lane| {
            entries
                .iter()
                .rposition(|entry| shows(entry, &|row| row.id == lane))
        })
        .or_else(|| child.lane.and_then(oldest))
        .or_else(|| {
            child.name.and_then(|name| {
                entries
                    .iter()
                    .rposition(|entry| shows(entry, &|row| row.name == name && row.id != child.id))
            })
        })
        .or_else(|| oldest(child.id))
}

/// What the strip draws: the entries it took out of the transcript and their rows.
#[derive(Default)]
pub(super) struct Strip {
    pub entries: Vec<usize>,
    pub lines: Vec<Line<'static>>,
}

/// The blank rows above a pinned card: the transcript's gap for a card of several rows, which a
/// pinned one always is, so the block above does not change it.
fn gap(look: &Look) -> usize {
    gap_rows(look, true, None, GapKind::Other)
}

/// The blank rows above the strip: the gap under the last transcript entry that draws a row, none
/// when the transcript has no such entry.
fn lead_gap(entries: &[Entry], cards: &[usize], look: &Look, expanded: bool, width: u16) -> usize {
    entries
        .iter()
        .enumerate()
        .rev()
        .filter(|(index, _)| !cards.contains(index))
        .any(|(_, entry)| match entry {
            Entry::Thinking { .. } => {
                !(look.hide_thinking && look.theme.thinking_hidden_label.is_empty())
            }
            // Only the redesign asks whether a card draws; classic spacing counts a hidden one.
            Entry::Tool(card) if look.redesign => {
                !card_rows(card, look, expanded, width).is_empty()
            }
            _ => true,
        })
        .then(|| gap(look))
        .unwrap_or(0)
}

/// The strip of `cards` at `width`, with `free` rows left for it and the transcript. It is empty when
/// there is no room, so the cards stay in the transcript. A card stands clear of the block above it
/// while the rows allow: the blank rows count towards the cap and never cut a card that fits without
/// them.
pub(super) fn strip(
    entries: &[Entry],
    cards: &[usize],
    look: &Look,
    expanded: bool,
    width: u16,
    free: u16,
) -> Strip {
    if cards.is_empty() {
        return Strip::default();
    }
    let blocks: Vec<_> = cards
        .iter()
        .filter_map(|&entry| match entries.get(entry) {
            Some(Entry::Tool(card)) => Some(card_rows(card, look, expanded, width)),
            _ => None,
        })
        .filter(|rows| !rows.is_empty())
        .collect();
    let total: usize = blocks.iter().map(Vec::len).sum();
    // At most half of the free rows, so the transcript keeps the other half.
    let cap = usize::from(free / 2).min(look.theme.approval_max_rows);
    let cut = total > cap;
    // One row for a card and one for the count is the least that says anything.
    if cut && cap < 2 {
        return Strip::default();
    }
    // The rows for cards and blanks; a cut strip gives its last row to the count.
    let room = if cut { cap - 1 } else { cap };
    // The card rows no blank may take: every card that fits whole, the first row of the card the
    // cut falls in, so no card loses its title to a blank, and at least two rows (a title and one
    // under it) of a strip that is cut.
    let keep = if cut {
        blocks
            .iter()
            .scan(0usize, |end, rows| {
                let start = *end;
                *end += rows.len();
                Some((start, *end))
            })
            .take_while(|&(start, _)| start < room)
            .last()
            .map_or(0, |(start, end)| if end <= room { end } else { start + 1 })
            .max(room.min(2))
    } else {
        total
    };
    let mut spare = room - keep;
    let mut above = if blocks.is_empty() {
        0
    } else {
        lead_gap(entries, cards, look, expanded, width)
    };
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut shown = 0;
    for rows in blocks {
        // A blank goes in only with a card row under it, so it never ends the strip.
        if above <= spare && lines.len() + above < room {
            spare -= above;
            lines.extend(std::iter::repeat_n(Line::default(), above));
        }
        let before = lines.len();
        lines.extend(rows.into_iter().take(room - before).map(|row| row.line));
        shown += lines.len() - before;
        above = gap(look);
    }
    if cut {
        let hidden = total - shown;
        lines.push(Line::styled(
            fill(&look.theme.approval_more, &[("count", &hidden.to_string())]),
            Style::default().fg(Color::Indexed(look.theme.tool_more)),
        ));
    }
    Strip {
        entries: cards.to_vec(),
        lines,
    }
}
