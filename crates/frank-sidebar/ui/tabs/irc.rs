//! IRC tab: the session tree's `irc:relay` history, oldest first, newest last.

use std::cell::{Cell, RefCell};

use frank_fmt::headline::{clip_words, headline};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::irc_relay::IrcRelay;
use crate::ui::kit;
use crate::ui::tabs::inbox::DELIVERED;

const DIM: Color = Color::Rgb(128, 128, 128);

/// The most rows the shared list scroll paints (`kit::render_scratch_scrolled`); it cuts what is past them.
const MAX_LINES: usize = 4000;

/// The headline rows made at one width, by each message's place in the list.
type Headlines = (usize, Vec<Option<Line<'static>>>);

thread_local! {
    /// Whether each message shows its wrapped full text in place of its headline.
    static FULL_TEXT: Cell<bool> = const { Cell::new(false) };
    /// The width of the last paint.
    static WIDTH: Cell<usize> = const { Cell::new(0) };
    /// Whether the tab runs in a host with no chat input, where its keys work without the column's focus.
    static STANDALONE: Cell<bool> = const { Cell::new(false) };
    /// The headline rows already made and the list version they came from. They are kept for two widths: an
    /// overflowing list is painted at the full width and again beside the scrollbar.
    static HEADLINES: RefCell<(u64, Vec<Headlines>)> = const { RefCell::new((0, Vec::new())) };
}

/// Marks this thread's host as one with no chat input (`frank panel`, `frank --tab`).
pub(crate) fn set_standalone() {
    STANDALONE.set(true);
}

/// Paint the published `irc:relay` rows; the shared list scroll handles overflow. The list is the
/// one source: the chat's feed (`sidebar_feed::irc::publish`) fills it from the session and the
/// daemon document, and `frank panel` and `frank --tab IRC` fill it from the daemon's `irc`
/// section alone (`tab_mode::publish`).
pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let (version, rows) = crate::irc_rows::versioned_rows();
    let width = usize::from(area.width);
    WIDTH.set(width);
    let mut lines: Vec<Line<'static>> =
        messages(version, &rows, width, FULL_TEXT.get()).flatten().take(usize::from(area.height)).collect();
    if lines.is_empty() {
        lines.push(Line::styled("no IRC messages yet", Style::default().fg(DIM)));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// Paints the row that names Enter at the foot of `area` and returns the rows above it. While Enter does not reach
/// the tab, or there is no message to open, it paints nothing and returns `area`.
pub(super) fn paint_hint(frame: &mut Frame<'_>, area: Rect) -> Rect {
    let works = STANDALONE.get() || crate::focused();
    if !works || area.height < 2 || !crate::irc_rows::has_messages() {
        return area;
    }
    let text = if FULL_TEXT.get() { "enter: headlines" } else { "enter: full text" };
    let line = Line::styled(kit::clip(text, usize::from(area.width)), Style::default().fg(DIM));
    frame.render_widget(Paragraph::new(line), Rect { y: area.bottom() - 1, height: 1, ..area });
    Rect { height: area.height - 1, ..area }
}

/// Enter: switches between headlines and full text. `top` is the list's first line on screen; returns the line its
/// message starts on after the switch. An empty list has nothing to switch.
pub(super) fn toggle(top: usize) -> usize {
    let (version, rows) = crate::irc_rows::versioned_rows();
    let full = FULL_TEXT.get();
    let mut shown = messages(version, &rows, WIDTH.get(), full).peekable();
    if shown.peek().is_none() {
        return top;
    }
    FULL_TEXT.set(!full);
    let mut end = 0;
    let above = shown
        .take_while(|lines| {
            end += lines.len();
            end <= top
        })
        .count();
    messages(version, &rows, WIDTH.get(), !full).take(above).map(|lines| lines.len()).sum()
}

fn relays(rows: &[crate::scene::ChatLine]) -> impl DoubleEndedIterator<Item = &IrcRelay> {
    rows.iter().filter_map(|row| row.irc.as_ref())
}

/// The lines of each message, oldest first. In full text the newest messages take the `MAX_LINES` rows first, and
/// from the first one that does not fit the older ones keep their headline, so no message leaves the list. A headline
/// is computed only when its message is taken, and then once per list version and width: the tab is painted into a
/// scratch area taller than the list, so a paint takes every message.
fn messages(
    version: u64,
    rows: &[crate::scene::ChatLine],
    width: usize,
    full: bool,
) -> impl Iterator<Item = Vec<Line<'static>>> {
    let count = relays(rows).count();
    let mut room = if full { MAX_LINES.saturating_sub(count) } else { 0 };
    let mut newest = Vec::new();
    for relay in relays(rows).rev() {
        if room == 0 {
            break;
        }
        let lines = full_lines(relay, width);
        // The count already holds one row for it.
        let Some(left) = room.checked_sub(lines.len() - 1) else { break };
        room = left;
        newest.push(lines);
    }
    relays(rows)
        .take(count - newest.len())
        .enumerate()
        .map(move |(at, relay)| vec![headline_row(version, count, at, relay, width)])
        .chain(newest.into_iter().rev())
}

/// The time, the sender and the recipient that open a message's row.
fn head(relay: &IrcRelay) -> String {
    let clock = crate::timestamp_label::clock_label(Some(relay.ts_ms))
        .unwrap_or_else(|| utc_clock(relay.ts_ms));
    format!("{clock} {} → {}  ", relay.from, relay.to)
}

/// `relay_line` of the message at `at` of the `count` in list `version`, made once and then reused.
fn headline_row(version: u64, count: usize, at: usize, relay: &IrcRelay, width: usize) -> Line<'static> {
    HEADLINES.with_borrow_mut(|(held, widths)| {
        if *held != version {
            *held = version;
            widths.clear();
        }
        let slot = widths.iter().position(|(made_at, _)| *made_at == width).unwrap_or_else(|| {
            // A third width is a resize: the older one goes.
            if widths.len() == 2 {
                widths.remove(0);
            }
            widths.push((width, vec![None; count]));
            widths.len() - 1
        });
        widths[slot].1[at].get_or_insert_with(|| relay_line(relay, width)).clone()
    })
}

fn relay_line(relay: &IrcRelay, width: usize) -> Line<'static> {
    let mut text = head(relay);
    text.push_str(&message_line(&relay.body, width.saturating_sub(text.width())));
    Line::from(text)
}

/// A message's whole text: on one row when it is one line that fits, else under its head, indented and wrapped.
fn full_lines(relay: &IrcRelay, width: usize) -> Vec<Line<'static>> {
    let head = head(relay);
    if !relay.body.contains('\n') && head.width() + relay.body.width() <= width {
        return vec![Line::from(head + &relay.body)];
    }
    let body = relay.body.replace('\t', "    ");
    let mut lines: Vec<Line<'static>> = wrap(head.trim_end(), width).into_iter().map(Line::from).collect();
    lines.extend(wrap(&body, width.saturating_sub(2)).into_iter().map(|line| Line::from(format!("  {line}"))));
    lines
}

/// `text` in rows of at most `width` cells, keeping its line breaks and indents. A row breaks at a space, or inside a
/// word longer than the row, so nothing is cut.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_end();
        while rest.width() > width {
            let mut used = 0;
            let fits = rest.char_indices().find(|(_, c)| {
                used += c.width().unwrap_or(0);
                used > width
            });
            let Some((cut, first)) = fits else { break };
            // A character wider than the row still takes one, so the loop moves on.
            let cut = if cut == 0 { first.len_utf8() } else { cut };
            let end = if rest[cut..].starts_with(' ') {
                cut
            } else {
                rest[..cut].rfind(' ').filter(|&at| !rest[..at].trim().is_empty()).unwrap_or(cut)
            };
            rows.push(rest[..end].trim_end().to_owned());
            rest = rest[end..].trim_start();
        }
        rows.push(rest.to_owned());
    }
    rows
}

/// The one row a message list gives `body` in `width` cells: the whole text when it fits, else the headline the chat
/// gives the same message, or the whole text cut when it has none. A `…` shows that text was left out. It only reads
/// the body, whose full text stays in the published row.
pub(crate) fn message_line(body: &str, width: usize) -> String {
    let whole = body.replace('\n', " ");
    if whole.width() <= width {
        return whole;
    }
    if width == 0 {
        return String::new();
    }
    // The delivered mark is the row's, not the message's.
    let message = body.strip_suffix(DELIVERED).unwrap_or(body);
    // One cell stays free for the `…` after a sentence that fits.
    let Some(mut text) = headline(message, width - 1, "…", UnicodeWidthStr::width) else {
        let words = whole.split_whitespace().collect::<Vec<_>>().join(" ");
        return clip_words(&words, width, "…", UnicodeWidthStr::width);
    };
    if !text.ends_with('…') && !same_words(&text, body) {
        text.push('…');
    }
    text
}

/// Whether `a` and `b` say the same, whatever their spacing, punctuation and markdown marks.
fn same_words(a: &str, b: &str) -> bool {
    let said = |c: &char| !c.is_whitespace() && !c.is_ascii_punctuation();
    a.chars().filter(said).eq(b.chars().filter(said))
}

/// UTC `HH:MM:SS` of a millisecond epoch timestamp.
fn utc_clock(ts_ms: u64) -> String {
    let day_secs = (ts_ms / 1000) % 86_400;
    format!("{:02}:{:02}:{:02}", day_secs / 3600, day_secs % 3600 / 60, day_secs % 60)
}
