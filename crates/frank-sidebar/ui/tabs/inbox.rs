//! Inbox column tab: the folder line, the list of the selected folder, and the reading pane of its
//! cursor row. The chat publishes the rows with `set_tab`; keys and clicks move the cursor here.

mod layout;
mod list;
mod pane;
mod reply;
mod time;

pub use reply::box_lines;

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, MutexGuard};

use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::irc_relay::IrcRelay;
use crate::scene::ChatLine;
use crate::ui::kit;
use crate::ui::lane_detail;

// Candidate A (the inbox-mail research note, look=term) tokens that no shared palette
// names yet. Rail, mute and fg reuse kit::HEADER, kit::DIM and theme's fg.
pub(super) const TITLE: Color = Color::Rgb(0, 175, 255);
pub(super) const GOLD: Color = Color::Rgb(255, 215, 0);
pub(super) const HOT: Color = Color::Rgb(255, 95, 95);
pub(super) const FG: Color = Color::Rgb(208, 208, 208);
pub(super) const DIM_TEXT: Color = Color::Rgb(88, 88, 88);
pub(super) const SELECTION: Color = Color::Rgb(58, 58, 58);
pub(super) const INPUT: Color = Color::Rgb(0, 205, 205);
pub(super) const OK: Color = Color::Rgb(95, 215, 95);
pub(super) const TAB_SEL_BG: Color = Color::Rgb(0, 95, 135);
pub(super) const TAB_SEL_FG: Color = Color::Rgb(238, 238, 238);

/// The folders in tab order: each one's label and the text its list shows while it is empty.
const FOLDERS: [(&str, &str); 4] = [
    ("Needs you", " nothing needs you"),
    ("From lanes", " nothing from lanes"),
    ("Done", " nothing answered yet"),
    ("Replies", " no replies yet"),
];
const FOLDER_COUNT: usize = FOLDERS.len();
/// The index of each folder in `FOLDERS`.
const NEEDS_YOU: usize = 0;
const FROM_LANES: usize = 1;
const DONE: usize = 2;
const REPLIES: usize = 3;

#[derive(Clone, Copy, Default)]
pub struct InboxFolder {
    pub count: usize,
    pub unread: usize,
}

pub struct PaneOption {
    pub label: String,
    pub note: Option<String>,
}

#[derive(Default)]
pub struct InboxPane {
    pub subject: String,
    pub meta: String,
    pub body: String,
    /// The body is drawn as markdown by the chat's reply renderer, when one is registered.
    pub markdown: bool,
    /// The picture's caption, or its file name when it has none; drawn under the body.
    pub picture: Option<String>,
    /// The thread's replies, one display line per entry, formatted by the caller; drawn after the body.
    pub thread: Vec<String>,
    pub options: Vec<PaneOption>,
    pub default: Option<usize>,
    pub settled: Option<String>,
}

#[derive(Default)]
pub struct InboxRow {
    pub unread: bool,
    pub urgent: bool,
    pub glyph: char,
    pub sender: String,
    pub subject: String,
    pub time: String,
    pub time_hot: bool,
    pub lane: Option<String>,
    pub item: Option<String>,
    /// The session entry a Replies row shows; the cursor follows it when a newer reply lands on top.
    pub entry: Option<String>,
    /// The hub message id a mail row shows.
    pub mail: Option<String>,
    /// The hub message ids of the mail folded into this item's row.
    pub folded: Vec<String>,
    pub reply: bool,
    /// A question: its reply is free text, so `r` opens the reply box on it.
    pub free_text: bool,
    /// A question that takes several options: its digits tick options and Enter answers with the ticks.
    pub multi: bool,
    pub pane: InboxPane,
}

/// One entry per folder, in `FOLDERS` order.
#[derive(Default)]
pub struct InboxTab {
    pub folders: [InboxFolder; FOLDER_COUNT],
    pub rows: [Vec<InboxRow>; FOLDER_COUNT],
    /// The hub message ids a row shows or has folded in, so the Work tab draws none of them again as an IRC line.
    pub placed: BTreeSet<String>,
}

/// A delivered IRC message the Work page lists as a `#` line under the From lanes rows. The cursor reaches it and
/// Enter opens it as it does a mail row, but it is no folder row, so no count or badge holds it.
pub(crate) struct IrcLine {
    /// The channel or agent the message went to; `row.sender` is who sent it.
    pub(crate) channel: String,
    /// The message as the reading view draws it. `mail` is its hub message id and `pane.body` its whole text.
    pub(crate) row: InboxRow,
}

/// Bounds how far a busy channel pushes the Work page's UNITS and TODOS down.
const IRC_LINES: usize = 3;

/// The `#` lines of the last Work paint, newest first, so a key acts on the line that is on screen.
static LINES: Mutex<Vec<IrcLine>> = Mutex::new(Vec::new());

/// The opened item's whole body, as far as the host's load has got.
enum FullBody {
    Loading,
    Loaded(String),
    Failed,
}

/// The item or mail message the reading view shows. Its row carries only an excerpt of the body: the host loads an
/// item's whole one, and a mail message's is read from the IRC rows.
struct Opened {
    /// The item id, or a mail row's hub message id.
    item: String,
    body: FullBody,
    /// Whether the host has taken the load request.
    requested: bool,
}

/// The one opened item. Closing the view or showing another row drops it, so opening it again loads again.
static FULL: Mutex<Option<Opened>> = Mutex::new(None);

/// The published tab. Lock order everywhere: `POS`, then `TAB`, then `LINES`, then `FULL`, then `VIEW`,
/// then `DRAWN`, then `TICKS`, then `PAGE_SCROLL`, then the reply box (`reply::REPLY`).
static TAB: Mutex<InboxTab> = Mutex::new(InboxTab {
    folders: [InboxFolder { count: 0, unread: 0 }; FOLDER_COUNT],
    rows: [const { Vec::new() }; FOLDER_COUNT],
    placed: BTreeSet::new(),
});

/// The selected folder and the cursor row in it, whether the reading view is open, and how many lines that
/// view has scrolled the cursor row's body. The cursor counts the folder's rows, then the `#` lines shown under them.
#[derive(Clone, Copy)]
struct Pos {
    folder: usize,
    cursor: usize,
    reading: bool,
    scroll: usize,
}

static POS: Mutex<Pos> = Mutex::new(Pos { folder: 0, cursor: 0, reading: false, scroll: 0 });

/// Whether the reading view of the cursor row is shown in place of the list.
fn reading_view(pos: &Pos) -> bool {
    pos.reading
}

/// The id of an item the reading view opened whose whole body the host has yet to load; returned once. The host
/// loads it off the paint thread and hands the answer to `set_body`.
pub fn take_body_request() -> Option<String> {
    let mut full = lock(&FULL);
    let opened = full.as_mut().filter(|opened| !opened.requested)?;
    opened.requested = true;
    Some(opened.item.clone())
}

/// A whole body as the reading view draws it: line breaks stay, a tab becomes a space, other control characters and
/// the surrounding blank space go.
fn readable(text: &str) -> String {
    let kept: String = text
        .chars()
        .filter_map(|c| match c {
            '\n' => Some('\n'),
            '\t' => Some(' '),
            c => (!c.is_control()).then_some(c),
        })
        .collect();
    kept.trim().to_owned()
}

/// The `#` lines the folder at `pos` shows: From lanes alone has them.
fn shown_lines<'a>(pos: &Pos, lines: &'a [IrcLine]) -> &'a [IrcLine] {
    if pos.folder == FROM_LANES { lines } else { &[] }
}

/// The row under the cursor: one of the folder's `rows`, or one of the `#` lines under them.
fn row_at<'a>(pos: &Pos, rows: &'a [InboxRow], lines: &'a [IrcLine]) -> Option<&'a InboxRow> {
    match pos.cursor.checked_sub(rows.len()) {
        None => rows.get(pos.cursor),
        Some(at) => shown_lines(pos, lines).get(at).map(|line| &line.row),
    }
}

/// The `#` line of `relay`; None for a send that was not delivered and for one a folder row shows or has folded in,
/// as `placed` holds.
fn irc_line(relay: &IrcRelay, placed: &BTreeSet<String>) -> Option<IrcLine> {
    if !relay.body.ends_with(DELIVERED) || placed.contains(&relay.id) {
        return None;
    }
    let body = relay_text(relay);
    Some(IrcLine {
        channel: relay.to.clone(),
        row: InboxRow {
            glyph: '#',
            sender: relay.from.clone(),
            time: crate::timestamp_label::clock_minutes(relay.ts_ms).unwrap_or_default(),
            mail: Some(relay.id.clone()),
            pane: InboxPane {
                subject: body.lines().next().unwrap_or_default().to_owned(),
                meta: format!("{} → {} · irc", relay.from, relay.to),
                body,
                ..Default::default()
            },
            ..Default::default()
        },
    })
}

/// Lists the newest messages of `rows` as the Work page's `#` lines, before it paints. The cursor follows the line it
/// is on: that line stays listed while newer ones push it out, and becomes the row that shows the message, or has it
/// folded in, once the folder holds one. A message another folder took leaves the list, and a reading view on it
/// closes. A cursor nobody has moved stays on the newest row.
pub(crate) fn list_irc_lines(rows: &[ChatLine]) {
    let mut pos = lock(&POS);
    let tab = lock(&TAB);
    let mut lines = lock(&LINES);
    if pos.folder != FROM_LANES {
        lines.clear();
        return;
    }
    let folder = &tab.rows[FROM_LANES];
    let follows = pos.reading || pos.cursor > 0 || lock(&PAGE_SCROLL).below > 0;
    let at = pos.cursor.checked_sub(folder.len()).filter(|&at| follows && at < lines.len());
    let held = at.map(|at| lines.swap_remove(at));
    let newest = || rows.iter().rev().filter_map(|row| row.irc.as_ref());
    *lines = newest().filter_map(|relay| irc_line(relay, &tab.placed)).take(IRC_LINES).collect();
    if let Some(held) = held {
        let id = held.row.mail.as_ref();
        let as_mail = folder
            .iter()
            .position(|row| row.mail.as_ref() == id || id.is_some_and(|id| row.folded.contains(id)));
        let listed = lines.iter().position(|line| line.row.mail == held.row.mail);
        if let Some(at) = as_mail.or(listed.map(|at| folder.len() + at)) {
            pos.cursor = at;
        } else if id.is_some_and(|id| tab.placed.contains(id)) {
            pos.reading = false;
        } else if pos.reading || newest().any(|relay| held.row.mail.as_ref() == Some(&relay.id)) {
            // It is older than every line listed.
            lines.truncate(IRC_LINES - 1);
            lines.push(held);
            pos.cursor = folder.len() + lines.len() - 1;
        }
    }
    pos.cursor = pos.cursor.min((folder.len() + lines.len()).saturating_sub(1));
}

/// Drops the `#` lines, which only the Work page lists, and with them a cursor or a reading view on one.
fn forget_irc_lines() {
    let mut pos = lock(&POS);
    let len = lock(&TAB).rows[pos.folder].len();
    lock(&LINES).clear();
    if pos.cursor >= len {
        pos.cursor = len.saturating_sub(1);
        pos.reading = false;
    }
}

/// The mark that ends the IRC row of a send that was delivered.
pub(super) const DELIVERED: &str = " [delivered]";

/// The whole text of `relay` as the reading view draws it, without its delivered mark.
pub(crate) fn relay_text(relay: &IrcRelay) -> String {
    readable(relay.body.strip_suffix(DELIVERED).unwrap_or(&relay.body))
}

/// The whole text of the hub message `id`, from the IRC tab's rows: the feed that lists a message as mail holds its
/// full body there under the same id. `None` once the message has left those rows.
fn mail_body(id: &str) -> Option<String> {
    let relay = crate::irc_rows::irc_rows().into_iter().filter_map(|row| row.irc).find(|relay| relay.id == id)?;
    Some(relay_text(&relay))
}

/// What the reading view opens for `row`: an item asks the host for its body, a mail message takes it from the IRC
/// rows now and keeps the row's excerpt, cut mark and all, when it is no longer there.
fn open_body(row: &InboxRow) -> Option<Opened> {
    if let Some(item) = &row.item {
        return Some(Opened { item: item.clone(), body: FullBody::Loading, requested: false });
    }
    let id = row.mail.as_ref()?;
    let body = mail_body(id).unwrap_or_else(|| row.pane.body.clone());
    Some(Opened { item: id.clone(), body: FullBody::Loaded(body), requested: true })
}

/// The answer to a load of `item`'s body. An answer for an item no longer open is dropped. The body is kept as
/// `readable` leaves it.
pub fn set_body<E>(item: &str, body: Result<String, E>) {
    let mut full = lock(&FULL);
    let Some(opened) = full.as_mut().filter(|opened| opened.item == item) else {
        return;
    };
    opened.body = match body {
        Ok(text) => FullBody::Loaded(readable(&text)),
        Err(_) => FullBody::Failed,
    };
}

/// Where the last render drew the body and its list, so a click can hit-test them, and how far its reading
/// view can scroll: the last offset and the body rows of one window. Both are 0 outside the reading view.
#[derive(Clone, Copy)]
struct View {
    body: Rect,
    list: Rect,
    start: usize,
    max_scroll: usize,
    page: u16,
}

static VIEW: Mutex<View> = Mutex::new(View { body: Rect::ZERO, list: Rect::ZERO, start: 0, max_scroll: 0, page: 0 });

/// The item the last render drew a reading pane for, the range of its option indexes it painted (a window
/// when they overflow the pane), and the terminal size it painted them at. A digit answers only a painted
/// option, by its own number. A resize can leave the column too small to render this tab at all, so a range
/// painted at another size no longer counts. A render that draws no options,
/// such as the redesign's Work list, leaves it empty.
static DRAWN: Mutex<Option<Drawn>> = Mutex::new(None);

struct Drawn {
    item: String,
    options: std::ops::Range<usize>,
    terminal: Option<(u16, u16)>,
}

/// The options a digit ticked on the multi-select question `item`, by index, in tick order. Only the cursor row's item
/// reads them; Esc and a folder change clear them.
static TICKS: Mutex<Option<(String, Vec<usize>)>> = Mutex::new(None);

/// The page the last paint drew. `set_tab` runs on feed threads, where the layout's thread-locals are unset.
static PAGE: AtomicU8 = AtomicU8::new(LIST_PAGE);
const LIST_PAGE: u8 = 0;
const TWO_PANE_PAGE: u8 = 1;
const WORK_PAGE: u8 = 2;

/// How far the Work page has scrolled below what its cursor shows, as the last paint found it.
struct PageScroll {
    /// The folder the scroll belongs to; another folder starts at 0.
    folder: &'static str,
    /// The lines scrolled past the cursor's offset.
    below: usize,
    /// The most lines it can scroll past that offset.
    max: usize,
    /// The cursor row is on screen while `below` is under this; 0 when there is no such row.
    cursor_end: usize,
    /// The cursor's offset.
    base: usize,
    /// The identity of each body line.
    keys: Vec<u64>,
    /// The body lines that fit on screen.
    height: usize,
}

static PAGE_SCROLL: Mutex<PageScroll> =
    Mutex::new(PageScroll { folder: "", below: 0, max: 0, cursor_end: 0, base: 0, keys: Vec::new(), height: 0 });

/// Records the Work paint of `folder`: its cursor's offset `base`, the identity `keys` of its body lines, the
/// `height` it paints them into, the `reach` lines past `base` to the page's end, and `cursor_end`, under which
/// scrolls keep the cursor row on screen. Returns the lines scrolled past `base`. A scroll starts only `at_end`; one
/// already made holds the first on-screen line of the last paint that kept its order against the rest of the page, so a
/// line that moved on its own does not drag the view. With none of them left the top stays put.
pub(crate) fn page_scroll(
    folder: &'static str,
    base: usize,
    keys: Vec<u64>,
    height: usize,
    reach: usize,
    at_end: bool,
    cursor_end: usize,
) -> usize {
    let mut page = lock(&PAGE_SCROLL);
    if page.folder != folder {
        page.folder = folder;
        page.below = 0;
    } else if page.below > 0 {
        let top = page.base + page.below;
        let shift = first_kept(&page.keys, &keys, top..top + page.height)
            .map_or(0, |(old, new)| new as isize - old as isize);
        page.below = top.saturating_add_signed(shift).saturating_sub(base);
    }
    page.max = if at_end || page.below > 0 { reach } else { 0 };
    page.below = page.below.min(page.max);
    page.base = base;
    page.keys = keys;
    page.height = height;
    page.cursor_end = cursor_end;
    page.below
}

/// The first line `on_screen` (old indexes) in the longest common subsequence of `old` and `new`, as its
/// `(old, new)` indexes. Hunt-Szymanski: of equally long subsequences the one with the later old lines wins.
fn first_kept(old: &[u64], new: &[u64], on_screen: Range<usize>) -> Option<(usize, usize)> {
    let mut positions: HashMap<u64, Vec<usize>> = HashMap::with_capacity(new.len());
    for (to, key) in new.iter().enumerate() {
        positions.entry(*key).or_default().push(to);
    }
    // Each link is a matched pair and the link before it in its chain.
    let mut links: Vec<(usize, usize, Option<usize>)> = Vec::with_capacity(old.len());
    // For each chain length, the link that ends such a chain at the smallest new index.
    let mut tails: Vec<usize> = Vec::new();
    for (from, key) in old.iter().enumerate() {
        // Descending, so one old line cannot follow itself in a chain.
        for &to in positions.get(key).into_iter().flatten().rev() {
            let len = tails.partition_point(|&link| links[link].1 < to);
            let before = len.checked_sub(1).map(|shorter| tails[shorter]);
            if len == tails.len() {
                tails.push(links.len());
            } else {
                tails[len] = links.len();
            }
            links.push((from, to, before));
        }
    }
    // The walk runs from the chain's end, so the last pair on screen is its first.
    std::iter::successors(tails.last().copied(), |&link| links[link].2)
        .map(|link| (links[link].0, links[link].1))
        .filter(|(from, _)| on_screen.contains(from))
        .last()
}

/// Whether the Work page has scrolled the cursor row off screen; a key that acts on that row then does nothing.
/// It reads the live scroll, so it holds between a scroll and the next paint. A reading view shows its row.
fn cursor_hidden(pos: &Pos) -> bool {
    if reading_view(pos) || PAGE.load(Ordering::Relaxed) != WORK_PAGE {
        return false;
    }
    let page = lock(&PAGE_SCROLL);
    page.below >= page.cursor_end
}

/// Whether the Work page on screen has lines that only a page scroll reaches.
fn page_scrolls() -> bool {
    PAGE.load(Ordering::Relaxed) == WORK_PAGE && lock(&PAGE_SCROLL).max > 0
}

/// Spends a list move of `delta` on the Work page's scroll first and returns what is left for the cursor: a move up
/// takes back the scroll, and a move down on the last row scrolls the page, as does the wheel's on a page already
/// scrolled.
fn scroll_page(cursor: usize, len: usize, delta: isize, wheel: bool) -> isize {
    if PAGE.load(Ordering::Relaxed) != WORK_PAGE {
        return delta;
    }
    let mut page = lock(&PAGE_SCROLL);
    if delta < 0 {
        let up = delta.unsigned_abs().min(page.below);
        page.below -= up;
        delta.saturating_add_unsigned(up)
    } else if len == 0 || cursor.saturating_add(1) >= len || (wheel && page.below > 0) {
        page.below = page.below.saturating_add(delta.unsigned_abs()).min(page.max);
        0
    } else {
        delta
    }
}

/// A list move by `delta`: the reply box closes, then the Work page's scroll and the cursor take it. A cursor that
/// moves ends the page scroll, so its row is on screen.
fn move_list(pos: &mut Pos, len: usize, delta: isize, wheel: bool) {
    reply::close();
    let left = scroll_page(pos.cursor, len, delta, wheel);
    if left != 0 && len > 0 {
        let cursor = list::step(pos.cursor, len, left);
        if cursor != pos.cursor {
            pos.cursor = cursor;
            lock(&PAGE_SCROLL).below = 0;
        }
    }
    pos.scroll = 0;
}

/// Records that the Work paint in progress has painted no option rows.
pub(crate) fn drew_no_options() {
    // The Work list is painted without `render_opened`, so a closed reading view drops its body here.
    if !reading_view(&lock(&POS)) {
        *lock(&FULL) = None;
    }
    PAGE.store(WORK_PAGE, Ordering::Relaxed);
    *lock(&DRAWN) = None;
}

fn terminal_size() -> Option<(u16, u16)> {
    crossterm::terminal::size().ok()
}

fn lock<T>(cell: &'static Mutex<T>) -> MutexGuard<'static, T> {
    cell.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Replaces the published tab. The selected folder stays. The cursor follows its row while that row is open
/// (the reading view, the reply box or the classic two-pane), in Replies and on a Work page whose cursor has left
/// the newest row or which has scrolled, and is otherwise clamped to the rows of the folder. An open view or reply
/// box whose row has left the folder closes to the list.
pub fn set_tab(tab: InboxTab) {
    let mut pos = lock(&POS);
    let before = *pos;
    let page = PAGE.load(Ordering::Relaxed);
    let open = pos.reading || reply::is_open();
    // The classic two-pane always has the cursor row open, and a newer reply on top shifts the Replies rows. On the
    // Work page an untouched cursor stays on the newest row.
    let follows = open
        || pos.folder == REPLIES
        || page == TWO_PANE_PAGE
        || page == WORK_PAGE && (pos.cursor > 0 || lock(&PAGE_SCROLL).below > 0);
    let mut published = lock(&TAB);
    let lines = lock(&LINES);
    let mut sent = false;
    // A sent reply moves the cursor to its item once a feed shows it in From lanes or Done.
    if let Some(item) = reply::follow() {
        let at = [FROM_LANES, DONE].into_iter().find_map(|folder| {
            tab.rows[folder]
                .iter()
                .position(|row| row.item.as_deref() == Some(item.as_str()))
                .map(|cursor| (folder, cursor))
        });
        if let Some((folder, cursor)) = at {
            // The classic two-pane shows the row beside the list, so it opens no view the user had not.
            let reading = pos.reading || page != TWO_PANE_PAGE;
            *pos = Pos { folder, cursor, reading, scroll: 0 };
            reply::settle_follow();
            sent = true;
        }
    }
    // The cursor's `#` line stays the same line under however many rows the folder now has.
    let line = pos.cursor.checked_sub(published.rows[pos.folder].len());
    if let Some(at) = line.filter(|&at| !sent && follows && at < shown_lines(&pos, &lines).len()) {
        pos.cursor = tab.rows[pos.folder].len() + at;
    } else if !sent && follows && let Some(old) = published.rows[pos.folder].get(pos.cursor) {
        // New rows arrive on top, so of equal rows the one as far from the end as before is the same.
        let from_end = published.rows[pos.folder].len() - pos.cursor;
        let rows = &tab.rows[pos.folder];
        let found = (0..rows.len())
            .filter(|&at| same_row(old, &rows[at]))
            .min_by_key(|&at| (rows.len() - at).abs_diff(from_end));
        match found {
            Some(cursor) => pos.cursor = cursor,
            // Answered or removed: nothing may be sent to the row that takes its place.
            None if open => {
                pos.reading = false;
                reply::close();
                // The Work page returns the selected folder to Needs you.
                if page == WORK_PAGE && pos.folder != NEEDS_YOU {
                    *pos = Pos { folder: NEEDS_YOU, cursor: 0, reading: false, scroll: 0 };
                    lock(&PAGE_SCROLL).below = 0;
                }
            }
            None => {}
        }
    }
    let len = tab.rows[pos.folder].len() + shown_lines(&pos, &lines).len();
    pos.cursor = pos.cursor.min(len.saturating_sub(1));
    pos.reading &= pos.cursor < len;
    reply::keep_for(tab.rows[pos.folder].get(pos.cursor).and_then(|row| row.item.as_deref()));
    // Another row under the cursor starts at its top; the same row keeps its scroll.
    let was = row_at(&before, &published.rows[before.folder], &lines).map(identity);
    if before.folder != pos.folder || was != row_at(&pos, &tab.rows[pos.folder], &lines).map(identity) {
        pos.scroll = 0;
    }
    *published = tab;
}

/// Whether two feeds' rows are the same one: by item id, else by entry id, else by mail id. Rows with no id match
/// by lane and body.
fn same_row(old: &InboxRow, new: &InboxRow) -> bool {
    if old.item.is_some() || new.item.is_some() {
        old.item == new.item
    } else if old.entry.is_some() || new.entry.is_some() {
        old.entry == new.entry
    } else if old.mail.is_some() || new.mail.is_some() {
        old.mail == new.mail
    } else {
        old.lane == new.lane && old.pane.body == new.pane.body
    }
}

/// What tells one row from another across feeds. A mail row's id says it alone; on any other row the body counts.
fn identity(row: &InboxRow) -> (Option<&str>, Option<&str>, Option<&str>, &str) {
    let body = if row.mail.is_some() { "" } else { row.pane.body.as_str() };
    (row.item.as_deref(), row.entry.as_deref(), row.mail.as_deref(), body)
}

/// Whether the reply box is open on the Inbox tab. While it is, the focused column takes the typed keys.
pub fn reply_open() -> bool {
    reply::is_open() && crate::active_tab().eq_ignore_ascii_case("Inbox")
}

/// Ends the reply box once the column shows another tab, so it does not outlive the tab it belongs to.
pub fn close_reply() {
    reply::close();
}

/// A key for the open reply box: Enter gives the item and its text to send, Esc closes the box, and on the
/// Work page without the mobile layout also the reading view that was opened for it.
pub fn reply_key(code: KeyCode) -> Option<(String, String)> {
    let sent = reply::key(code);
    if code == KeyCode::Esc && !crate::inbox_mobile() && crate::ui::strip::is_redesign() {
        lock(&POS).reading = false;
        clear_ticks();
    }
    sent
}

/// The tab badge: the Needs you folder's rows, the open items a person must act on.
pub fn count() -> usize {
    lock(&TAB).folders[NEEDS_YOU].count
}

/// The selected folder as the Work body draws it.
pub(crate) struct SelectedFolder<'a> {
    pub(crate) name: &'static str,
    pub(crate) needs_you: bool,
    pub(crate) count: usize,
    pub(crate) rows: &'a [InboxRow],
    /// The `#` lines under the rows. `count` leaves them out.
    pub(crate) lines: &'a [IrcLine],
    /// The cursor's row, counting `rows` and then `lines`; None when there is neither.
    pub(crate) cursor: Option<usize>,
    /// The other folders' names in the order Right reaches them, so Left reaches the last.
    pub(crate) others: [&'static str; FOLDER_COUNT - 1],
}

/// The selected folder as the published tab holds it, read without drawing. The position, tab and `#` line locks are
/// held while `f` runs, so folder, cursor and rows agree, and `f` must call nothing here that takes a lock.
pub(crate) fn with_selected_folder<R>(f: impl FnOnce(&SelectedFolder<'_>) -> R) -> R {
    let pos = lock(&POS);
    let tab = lock(&TAB);
    let lines = lock(&LINES);
    let rows = &tab.rows[pos.folder];
    let lines = shown_lines(&pos, &lines);
    f(&SelectedFolder {
        name: FOLDERS[pos.folder].0,
        needs_you: pos.folder == NEEDS_YOU,
        count: tab.folders[pos.folder].count,
        rows,
        lines,
        cursor: (pos.cursor < rows.len() + lines.len()).then_some(pos.cursor),
        others: std::array::from_fn(|i| FOLDERS[(pos.folder + 1 + i) % FOLDER_COUNT].0),
    })
}

/// Clears any pending cursor follow for a sent reply.
pub fn forget_reply_follow() {
    reply::settle_follow();
}

/// Whether the reading view is currently shown.
pub fn reading_view_shown() -> bool {
    reading_view(&lock(&POS))
}

/// Puts the cursor on `item`'s row, in whichever folder lists it, and opens its reading view under either design, a
/// lane's item too. An item already open keeps its scroll. Says whether a folder lists the item.
pub fn open_item(item: &str) -> bool {
    let mut pos = lock(&POS);
    let tab = lock(&TAB);
    let at = tab.rows.iter().enumerate().find_map(|(folder, rows)| {
        rows.iter().position(|row| row.item.as_deref() == Some(item)).map(|cursor| (folder, cursor))
    });
    let Some((folder, cursor)) = at else {
        return false;
    };
    if !pos.reading || (pos.folder, pos.cursor) != (folder, cursor) {
        reply::close();
        *pos = Pos { folder, cursor, reading: true, scroll: 0 };
        lock(&PAGE_SCROLL).below = 0;
    }
    true
}

/// The cursor row's item id and one entry per option, for the digit answer: `Some(label)` while the option is
/// on screen, `None` when the row has it but the last render did not draw it. The redesign's Work list draws
/// no options, so there every entry is `None`; its full-width reading view draws them.
pub fn inbox_answer_target() -> Option<(String, Vec<Option<String>>)> {
    // The lane view covers the pane, so its row's digits are not on screen.
    if lane_detail::is_open() {
        return None;
    }
    let pos = *lock(&POS);
    if crate::inbox_mobile() && !reading_view(&pos) {
        return None;
    }
    let tab = lock(&TAB);
    let row = tab.rows[pos.folder].get(pos.cursor)?;
    let item = row.item.clone()?;
    if row.pane.options.is_empty() {
        return None;
    }
    let drawn = drawn_options(&item, &pos);
    let labels = row.pane.options.iter().enumerate()
        .map(|(index, option)| drawn.contains(&index).then(|| option.label.clone()))
        .collect();
    Some((item, labels))
}

/// The option indexes the last render drew for `item`. A hidden cursor row keeps its digits, which are taken as on
/// every Work list and answer nothing; a resize leaves none drawn.
fn drawn_options(item: &str, pos: &Pos) -> std::ops::Range<usize> {
    lock(&DRAWN)
        .as_ref()
        .filter(|drawn| !cursor_hidden(pos) && drawn.item == item && drawn.terminal == terminal_size())
        .map_or(0..0, |drawn| drawn.options.clone())
}

/// The options ticked on `item`, in tick order; none for any other item.
pub(super) fn ticks_of(item: &str) -> Vec<usize> {
    lock(&TICKS)
        .as_ref()
        .filter(|(ticked_item, _)| ticked_item == item)
        .map_or_else(Vec::new, |(_, ticked)| ticked.clone())
}

/// Drops the digit answer's ticks.
fn clear_ticks() {
    *lock(&TICKS) = None;
}

/// A digit on the cursor row when it is a multi-select question: ticks or unticks the option at that position, if the
/// last render drew it, and takes the digit. A digit past the question's options is not taken. Says whether it took
/// the digit; any other row takes none, so its digit answers as before.
pub fn inbox_tick_digit(digit: usize) -> bool {
    if lane_detail::is_open() {
        return false;
    }
    let pos = *lock(&POS);
    if crate::inbox_mobile() && !reading_view(&pos) {
        return false;
    }
    let tab = lock(&TAB);
    let Some(row) = tab.rows[pos.folder].get(pos.cursor).filter(|row| row.multi) else {
        return false;
    };
    let Some(item) = row.item.as_deref() else {
        return false;
    };
    let Some(index) = digit.checked_sub(1).filter(|&index| index < row.pane.options.len()) else {
        return false;
    };
    if drawn_options(item, &pos).contains(&index) {
        let mut ticked = ticks_of(item);
        match ticked.iter().position(|&tick| tick == index) {
            Some(at) => {
                ticked.remove(at);
            }
            None => ticked.push(index),
        }
        *lock(&TICKS) = Some((item.to_owned(), ticked));
    }
    true
}

/// Enter in the reading view of a multi-select question with at least one option ticked: the item and the ticked
/// labels in tick order, which the caller sends as its answer. The ticks clear. None otherwise, and while the reply
/// box is open, which takes Enter, and while the column shows another tab than Inbox, whose hidden ticks stay put.
pub fn inbox_multi_enter() -> Option<(String, Vec<String>)> {
    if lane_detail::is_open() || reply::is_open() || !crate::active_tab().eq_ignore_ascii_case("Inbox") {
        return None;
    }
    let pos = *lock(&POS);
    if !reading_view(&pos) {
        return None;
    }
    let tab = lock(&TAB);
    let row = tab.rows[pos.folder].get(pos.cursor).filter(|row| row.multi)?;
    let item = row.item.clone()?;
    let ticked = ticks_of(&item);
    if ticked.is_empty() {
        return None;
    }
    clear_ticks();
    let labels = ticked
        .iter()
        .filter_map(|&index| row.pane.options.get(index).map(|option| option.label.clone()))
        .collect();
    Some((item, labels))
}

/// The cursor row's item id on the Done folder, for the undo key. The chat checks that the item is answered.
pub fn inbox_reopen_target() -> Option<String> {
    // The same guards as the digit answer: a hidden row takes no key.
    if lane_detail::is_open() {
        return None;
    }
    let pos = *lock(&POS);
    if crate::inbox_mobile() && !reading_view(&pos) {
        return None;
    }
    if pos.folder != DONE || cursor_hidden(&pos) {
        return None;
    }
    let tab = lock(&TAB);
    tab.rows[DONE].get(pos.cursor)?.item.clone()
}

/// The cursor row's entry id and reply text on the Replies folder, for the quote key. Only while the
/// column paints this tab: the chat's selection stays on the last built-in id while an extension tab
/// is shown, so a guard on the selection alone lets `q` quote from a tab that must ignore it.
pub fn inbox_quote_target() -> Option<(String, String)> {
    if crate::active_builtin() != Some("inbox") {
        return None;
    }
    // The same guards as the digit answer: a hidden row takes no key.
    if lane_detail::is_open() {
        return None;
    }
    let pos = *lock(&POS);
    if crate::inbox_mobile() && !reading_view(&pos) {
        return None;
    }
    if pos.folder != REPLIES || cursor_hidden(&pos) {
        return None;
    }
    let tab = lock(&TAB);
    let row = tab.rows[REPLIES].get(pos.cursor)?;
    Some((row.entry.clone()?, row.pane.body.clone()))
}

/// Moves the reading view's scroll by `delta` lines, within what the last paint can show.
fn scroll_by(pos: &mut Pos, delta: isize) {
    let max = lock(&VIEW).max_scroll;
    pos.scroll = pos.scroll.min(max).saturating_add_signed(delta).min(max);
}

/// alt+j and alt+k reach the column as `j` and `k`. On the redesign's Work page Enter opens the reading view of
/// every row and every `#` line under them, with or without the mobile layout. On the classic tab Enter opens the cursor row's lane; a row with
/// no lane view opens its reading view on the mobile layout, and without it only when it is an item. An item row
/// whose excerpt is cut opens its reading view first, and the next Enter opens its lane. `r` opens the reply box,
/// in the reading view on the mobile layout and the Work page. In the reading view `j`, `k`, the arrows, PageUp
/// and PageDown scroll the body; elsewhere they move the cursor, the page keys by one list window. On the Work page
/// the page keys move by the painted height less one row, a move down on the last row scrolls the page to the lines
/// below, a move up scrolls back before the cursor moves, a key that moves the cursor brings its row into view,
/// and `r` and Enter do nothing while the cursor row is scrolled off screen.
pub fn key(code: KeyCode) -> bool {
    let mut pos = lock(&POS);
    let tab = lock(&TAB);
    let lines = lock(&LINES);
    let len = tab.rows[pos.folder].len() + shown_lines(&pos, &lines).len();
    let scrolls = reading_view(&pos) && !lane_detail::is_open();
    match code {
        KeyCode::Char('j') | KeyCode::Down if scrolls => {
            scroll_by(&mut pos, 1);
            true
        }
        KeyCode::Char('k') | KeyCode::Up if scrolls => {
            scroll_by(&mut pos, -1);
            true
        }
        KeyCode::PageDown | KeyCode::PageUp if scrolls => {
            let page = isize::try_from(lock(&VIEW).page.max(1)).unwrap_or(1);
            scroll_by(&mut pos, if code == KeyCode::PageUp { -page } else { page });
            true
        }
        KeyCode::Char('j') | KeyCode::Down if len > 0 || page_scrolls() => {
            move_list(&mut pos, len, 1, false);
            true
        }
        KeyCode::Char('k') | KeyCode::Up if len > 0 || page_scrolls() => {
            move_list(&mut pos, len, -1, false);
            true
        }
        KeyCode::PageDown | KeyCode::PageUp if len > 0 || page_scrolls() => {
            // The Work paint draws no list window, so its page is the painted body.
            let rows = if PAGE.load(Ordering::Relaxed) == WORK_PAGE {
                crate::ui::redesign::work::painted_height().saturating_sub(1)
            } else {
                usize::from(lock(&VIEW).list.height)
            };
            let page = isize::try_from(rows.max(1)).unwrap_or(1);
            let delta = if code == KeyCode::PageUp { -page } else { page };
            move_list(&mut pos, len, delta, false);
            true
        }
        // Taken, so a hidden row's key reaches nothing else.
        KeyCode::Char('r') | KeyCode::Enter if cursor_hidden(&pos) => true,
        KeyCode::Char('r') => {
            let opened = tab.rows[pos.folder].get(pos.cursor).is_some_and(reply::open);
            // On the mobile layout and the Work page the reply box opens in the reading view.
            if opened && (crate::inbox_mobile() || crate::ui::strip::is_redesign()) && !pos.reading {
                pos.reading = true;
                pos.scroll = 0;
            }
            opened
        }
        KeyCode::Enter => {
            let work_page = crate::ui::strip::is_redesign();
            match row_at(&pos, &tab.rows[pos.folder], &lines) {
                // The Work page does not host the lane view, so its lane rows open like any other.
                // An item with a cut excerpt is read first: its lane view opens from the reading view.
                Some(row)
                    if !work_page
                        && (pos.reading || row.item.is_none() || !row.pane.body.ends_with('…'))
                        && reply::open_lane(row) => true,
                // A row that opened no lane view opens the reading view on the mobile layout and on the Work page,
                // and on the classic two-pane when it is an item, whose pane shows only an excerpt.
                Some(row) if crate::inbox_mobile() || work_page || row.item.is_some() => {
                    if !pos.reading {
                        pos.reading = true;
                        pos.scroll = 0;
                    }
                    true
                }
                _ => false,
            }
        }
        KeyCode::Esc if reading_view(&pos) => {
            reply::close();
            pos.reading = false;
            clear_ticks();
            true
        }
        // Steps the folders in the order `click` and the folder line use: Right to the next, Left to the previous.
        KeyCode::Left | KeyCode::Right if !reading_view(&pos) && !lane_detail::is_open() => {
            let folders = tab.rows.len();
            let next = if code == KeyCode::Right { pos.folder + 1 } else { pos.folder + folders - 1 };
            reply::close();
            *pos = Pos { folder: next % folders, cursor: 0, reading: false, scroll: 0 };
            lock(&PAGE_SCROLL).below = 0;
            clear_ticks();
            true
        }
        _ => false,
    }
}

/// The mouse wheel moves by `rows` as the keys do, the body in the reading view and the cursor or the Work page
/// elsewhere, except that a turn down on a scrolled Work page scrolls it further; false when the folder has no rows
/// and the page has nothing to scroll.
pub fn wheel(up: bool, rows: usize) -> bool {
    let mut pos = lock(&POS);
    let tab = lock(&TAB);
    let len = tab.rows[pos.folder].len() + shown_lines(&pos, &lock(&LINES)).len();
    if len == 0 && !page_scrolls() {
        return false;
    }
    let delta = isize::try_from(rows).unwrap_or(isize::MAX);
    let delta = if up { -delta } else { delta };
    if reading_view(&pos) && !lane_detail::is_open() {
        scroll_by(&mut pos, delta);
    } else {
        move_list(&mut pos, len, delta, true);
    }
    true
}

/// A left click in the body. On the folder line it selects that folder; on a list row it selects
/// that row.
pub fn click(column: u16, row: u16) {
    if lane_detail::is_open() {
        return;
    }
    let view = *lock(&VIEW);
    let mut pos = lock(&POS);
    if reading_view(&pos) {
        return;
    }
    let tab = lock(&TAB);
    if row == view.body.y {
        let at = usize::from(column.saturating_sub(view.body.x));
        let spans = list::folder_spans(&tab, usize::from(view.body.width));
        if let Some(folder) = spans.iter().position(|&(start, end)| (start..end).contains(&at)) {
            reply::close();
            *pos = Pos { folder, cursor: 0, reading: false, scroll: 0 };
            lock(&PAGE_SCROLL).below = 0;
            clear_ticks();
        }
    } else if view.list.contains(Position::new(column, row)) {
        let index = view.start + usize::from(row - view.list.y);
        if index < tab.rows[pos.folder].len() {
            reply::close();
            pos.cursor = index;
            pos.scroll = 0;
        }
    }
}

fn rule_line(width: usize) -> Line<'static> {
    Line::from(Span::styled("─".repeat(width), Style::default().fg(DIM_TEXT)))
}

/// Paints `lines` into `rect`, clipped to the column's `area` so a short column draws nothing past
/// its end.
fn paint(frame: &mut Frame<'_>, area: Rect, rect: Rect, lines: Vec<Line<'static>>) {
    frame.render_widget(Paragraph::new(lines), rect.intersection(area));
}

/// Paints what is open in place of the list, full width in `area`: the lane view, else the reading view of
/// the cursor row. Says whether it painted; when it did not, the caller draws its list. The
/// classic tab and the redesign's Work page share it; the lane view is the classic tab's only.
pub(crate) fn render_opened(frame: &mut Frame<'_>, area: Rect) -> bool {
    *lock(&DRAWN) = None;
    // `VIEW.body` stays zero here: the redesign list never writes `VIEW`, so a leftover body rect would let a
    // click on its first row select a folder.
    // Enter on a lane row opens the lane's open-lane view in the body, as the Agents tab does.
    if lane_detail::is_open() && lane_detail::draw(frame, area, None) {
        *lock(&VIEW) = View { body: Rect::ZERO, list: Rect::ZERO, start: 0, max_scroll: 0, page: 0 };
        return true;
    }
    let pos = *lock(&POS);
    if !reading_view(&pos) {
        *lock(&FULL) = None;
        return false;
    }
    let tab = lock(&TAB);
    let lines = lock(&LINES);
    let row = row_at(&pos, &tab.rows[pos.folder], &lines);
    let id = row.and_then(|row| row.item.as_deref().or(row.mail.as_deref()));
    let mut full = lock(&FULL);
    if full.as_ref().map(|opened| opened.item.as_str()) != id {
        *full = row.and_then(open_body);
    }
    let body = full.as_ref().map(|opened| &opened.body);
    let (max_scroll, page) =
        row.map_or((0, 0), |row| pane::paint_reading(frame, area, area, row, pos.scroll, true, body));
    *lock(&VIEW) = View { body: Rect::ZERO, list: Rect::ZERO, start: 0, max_scroll, page };
    true
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let mobile = crate::inbox_mobile();
    PAGE.store(if mobile { LIST_PAGE } else { TWO_PANE_PAGE }, Ordering::Relaxed);
    forget_irc_lines();
    if render_opened(frame, area) {
        return;
    }
    let pos = *lock(&POS);
    let tab = lock(&TAB);
    let rows = &tab.rows[pos.folder];
    let width = usize::from(area.width);
    let one_row = |y: u16| Rect { y, height: 1, ..area };

    paint(frame, area, one_row(area.y.saturating_add(1)), vec![rule_line(width)]);

    let content = Rect { y: area.y.saturating_add(2), height: area.height.saturating_sub(2), ..area };
    let list_rows = u16::try_from(rows.len().max(1)).unwrap_or(u16::MAX);
    let areas = if mobile { layout::list_only(content) } else { layout::split(content, list_rows) };

    let start = list::window_start(rows.len(), pos.cursor, usize::from(areas.list.height));
    let indicator = kit::scroll_indicator(start, usize::from(areas.list.height), rows.len());
    let indicator_width = indicator.as_ref().map_or(0, |text| text.chars().count());
    let mut folder = list::folder_line(&tab, pos.folder, width.saturating_sub(indicator_width));
    if let Some(indicator) = indicator {
        let gap = width.saturating_sub(folder.width() + indicator_width);
        folder.spans.push(Span::raw(" ".repeat(gap)));
        folder.spans.push(Span::styled(indicator, Style::default().fg(DIM_TEXT)));
    }
    paint(frame, area, one_row(area.y), vec![folder]);
    let list_width = usize::from(areas.list.width);
    let list_lines = if rows.is_empty() {
        vec![Line::from(Span::styled(FOLDERS[pos.folder].1, Style::default().fg(DIM_TEXT)))]
    } else {
        rows.iter()
            .enumerate()
            .skip(start)
            .take(usize::from(areas.list.height))
            .map(|(index, row)| list::row_line(row, index == pos.cursor, list_width))
            .collect()
    };
    paint(frame, area, areas.list, list_lines);

    if let Some(rule) = areas.rule {
        paint(frame, area, rule, vec![rule_line(usize::from(rule.width))]);
    }
    if let Some(divider) = areas.divider {
        let bar = Line::from(Span::styled("│", Style::default().fg(DIM_TEXT)));
        paint(frame, area, divider, vec![bar; usize::from(divider.height)]);
    }

    if let (false, Some(row)) = (mobile, rows.get(pos.cursor)) {
        pane::paint_reading(frame, area, areas.pane, row, pos.scroll, false, None);
    }

    *lock(&VIEW) = View { body: area, list: areas.list, start, max_scroll: 0, page: 0 };
}

