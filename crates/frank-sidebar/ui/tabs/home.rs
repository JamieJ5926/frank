//! The Home tab: its top half is the Home rows and its bottom half is the live Agents tree, which keeps
//! the Agents tab's selection and keys (`agents::STATE`, so the two tabs show one selected row). `s`
//! steps the share of the body the tree half takes: 50%, 33%, 67% and round again. On a short body
//! every section is bounded and QUEUE scrolls when it overflows: `J`/`K` or the wheel
//! over its rect move it. With `panel.agentsChatSplit` on and the panel wide enough, the open chat takes the right half
//! of the AGENTS area under its rule, beside the tree (`lane_detail::draw_split`); the rows above it stay full width.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use crate::panel_scroll::PanelScroll;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Position, Rect};
use ratatui::Frame;

use crate::mock_design::{CHAT_MIN, St, TREE_MIN};
use crate::ui::lane_detail;

/// Percent of the body the tree half takes, in the order `s` steps through them; the default is 50.
const SPLITS: [u16; 3] = [50, 33, 67];

thread_local! {
    /// Index into [`SPLITS`] of the split this thread shows: the 50/50 default until `s` steps it.
    static SPLIT: Cell<usize> = const { Cell::new(0) };
    /// The scrolling list's offset and the screen rect it painted into, with its body row count.
    static LIST: RefCell<ListState> = const { RefCell::new(ListState::new()) };
}

/// The scrolling list (QUEUE): its offset, the screen rect its section painted into (empty when
/// neither overflows) and its body row count without the heading.
struct ListState {
    scroll: PanelScroll,
    rect: Rect,
    total: usize,
}

impl ListState {
    const fn new() -> Self {
        Self { scroll: PanelScroll { offset: 0 }, rect: Rect { x: 0, y: 0, width: 0, height: 0 }, total: 0 }
    }
}

/// Most token-rate samples Home keeps: the widest its graph draws, one cell a sample.
pub(crate) const RATE_SAMPLES: usize = 60;

/// What Home paints from: the sections the host last set, and the token rate of the run across its last feeds.
#[derive(Clone)]
pub(crate) struct HomeFeed {
    pub(crate) data: HomeData,
    /// The run's tokens per second, one sample per [`set_home_data`], oldest first and at most [`RATE_SAMPLES`].
    /// Empty when no lane runs.
    pub(crate) rates: VecDeque<u32>,
}

/// The Home tab's live feed, as the host last set it; `None` until a host sets some.
static LIVE: Mutex<Option<HomeFeed>> = Mutex::new(None);

/// The Home tab's live sections as plain data. The host fills it from its feed and calls
/// [`set_home_data`]; a value the feed does not send is `None` or empty, and the Home tab draws `-` for it.
#[derive(Debug, Clone, Default)]
pub struct HomeData {
    /// Every lane the feed names, in roster order; RUNNING lists the active ones. Its heading counts none of them: it
    /// draws the daemon's tally (`running::set_running`).
    pub lanes: Vec<HomeLane>,
    /// The running background jobs the feed names, one row each; RUNNING lists them after the lanes.
    pub jobs: Vec<HomeLane>,
    /// The ACCOUNTS rows, in the order the feed gives them.
    pub accounts: Vec<HomeAccount>,
    /// The lanes landing now; None when the feed sends no land heads.
    pub land_heads: Option<Vec<HomeLand>>,
    /// The build-slot tickets; None when the feed sends no build queue.
    pub builds: Option<Vec<HomeBuild>>,
    /// The gate builds waiting for a build slot; None when the feed sends no count.
    pub gates_queued: Option<u32>,
    /// One entry per machine, in the feed's order.
    pub devices: Vec<HomeDevice>,
}

/// The run as a whole. The rate and the run's identity cover every lane still running, whichever state it draws
/// as; the cost covers the lanes RUNNING lists.
impl HomeData {
    fn running(&self) -> impl Iterator<Item = &HomeLane> {
        self.lanes.iter().filter(|lane| lane.running)
    }

    /// The run's tokens per second; None when no running lane has a rate.
    pub(crate) fn run_tok_s(&self) -> Option<u32> {
        self.running().filter_map(|lane| lane.tok_s).reduce(u32::saturating_add)
    }

    /// What the lanes RUNNING lists have cost so far, None when none of them has a known cost, and whether one of
    /// them has no known cost, so that sum is only a part of the whole.
    pub(crate) fn run_cost(&self) -> (Option<u64>, bool) {
        let listed = || self.lanes.iter().filter(|lane| lane.state.active());
        let sum = listed().filter_map(|lane| lane.cost_micros).reduce(u64::saturating_add);
        (sum, listed().any(|lane| lane.cost_micros.is_none()))
    }

    /// Whether `next` still runs a lane this feed ran, so both belong to one run.
    fn same_run(&self, next: &HomeData) -> bool {
        next.running().any(|lane| self.running().any(|old| old.id == lane.id))
    }
}

/// One RUNNING lane. `None` values draw `-`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeLane {
    /// The lane id, which tells one run from the next; `name` is not unique.
    pub id: String,
    pub name: String,
    /// The lane's state: the mock's `St`, which names the state and draws its glyph and colour.
    pub state: St,
    /// Whether the lane is still running; a lane stopped at its budget draws as stalled but is not.
    pub running: bool,
    /// Whether the lane counts toward its machine's running lanes, as frank status counts them: every lane but a peer's own top-level row (an id with a '/' but no parent).
    pub counted: bool,
    pub seat: String,
    /// The model id, as the feed names it; None when the lane names none.
    pub model: Option<String>,
    /// The thinking level the lane runs at; None when the lane names none.
    pub thinking: Option<String>,
    /// Seconds the row's TIME shows: a running lane's working time since its last activity, and admission to settle once settled; None when the feed does not carry it.
    pub elapsed_secs: Option<u32>,
    /// Seconds since the lane was admitted (to its settle once settled); the order Devices lists its running lanes in. None when the feed does not carry it.
    pub running_secs: Option<u32>,
    /// The lane's total tokens; None when the feed does not carry them.
    pub tokens: Option<u32>,
    /// The lane's price so far in millionths of a US dollar; None when it is not known.
    pub cost_micros: Option<u64>,
    /// The lane's tokens per second. `Some(0)` draws blank, a lane that is not streaming; None when the feed
    /// carries no rate.
    pub tok_s: Option<u32>,
    /// The line the NOW column shows: the lane's action, or its error when it failed.
    pub now: String,
    /// The machine the lane runs on; None when the daemon names none.
    pub machine: Option<String>,
    /// The project the lane works in, as the feed names it (a path, or a bare name); None when it names none.
    pub project: Option<String>,
}

/// One ACCOUNTS row: an account or a provider, its plan windows, and a note.
#[derive(Debug, Clone, PartialEq)]
pub struct HomeAccount {
    pub name: String,
    /// The provider the account draws from, as the feed names it; it picks the row's colour.
    pub provider: String,
    pub windows: Vec<HomePlanWindow>,
    /// The text after the windows, such as a balance; empty when there is none.
    pub note: String,
    /// True when the account's last request failed; the row draws its note as a failure.
    pub failed: bool,
}

/// One plan window of an ACCOUNTS row: its label, the percent used, and the time until it resets.
#[derive(Debug, Clone, PartialEq)]
pub struct HomePlanWindow {
    pub label: String,
    pub percent: u32,
    pub reset: String,
}

/// One landing lane of the QUEUE section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeLand {
    /// The lane's place in the land queue, from 1.
    pub position: u32,
    /// The unit the lane lands; `-` when the feed omits it.
    pub unit: String,
    pub lane: String,
    /// The lane whose branch the head lands, found by its label.
    pub unit_lane: Option<String>,
    /// The short sha the lane lands; `-` when the feed omits it.
    pub sha: String,
    /// The landing lane's activity word; `-` when the feed omits it.
    pub status: String,
    pub state: St,
}

/// One build-slot ticket of the QUEUE section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeBuild {
    pub lane: String,
    pub command: String,
    /// The ticket's status, such as `running 0:42` or `waiting 1:10`.
    pub status: String,
    /// True while the ticket holds a build slot; false while it waits for one.
    pub running: bool,
    /// The machine the ticket names: `local` for this machine; None when it names none.
    pub machine: Option<String>,
    /// The agent that owns the ticket; None when the feed names none.
    pub owner: Option<String>,
    /// Seconds the ticket has held a build slot; None when the feed does not carry it.
    pub held_secs: Option<u64>,
    /// Why the ticket waits, such as a short machine; None when the feed names none.
    pub reason: Option<String>,
    /// Seconds the ticket has waited for a build slot; None while it holds one.
    pub waited_secs: Option<u64>,
}

impl HomeBuild {
    /// The agent name a build row shows: its owner, else the slot holder the ticket names.
    pub fn name(&self) -> &str {
        self.owner.as_deref().unwrap_or(&self.lane)
    }

    /// The gate builds waiting for a slot on `machine`; None when there is no build queue. A waiting ticket that
    /// names no machine sits in this machine's own queue, so it counts when `home` is true.
    pub fn gate_queued(builds: Option<&[HomeBuild]>, machine: &str, home: bool) -> Option<u32> {
        let queued = builds?.iter().filter(|build| {
            !build.running
                && build.lane.starts_with("gate-")
                && build.machine.as_deref().map_or(home, |named| named == machine)
        });
        Some(u32::try_from(queued.count()).unwrap_or(u32::MAX))
    }
}

/// One DEVICES row: a machine and its meters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeDevice {
    pub name: String,
    /// True for this machine.
    pub home: bool,
    /// Whether the machine answered its last poll.
    pub reachable: bool,
    /// Whether a report from the machine is in; the daemon marks this machine reachable before its first one.
    pub reported: bool,
    /// Whole-machine CPU use, from 0 to 100, rounded down.
    pub cpu: Option<u32>,
    /// Memory in use, as a percent of the machine's memory, rounded down.
    pub mem: Option<u32>,
    /// The first GPU's use, from 0 to 100.
    pub gpu: Option<u32>,
    /// The disk in use, from 0 to 100.
    pub disk: Option<u32>,
    /// Gate slots held on the machine.
    pub gate_run: Option<u32>,
    /// Gate slots the machine has.
    pub gate_total: Option<u32>,
    /// Gate builds queued for the machine, as [`HomeBuild::gate_queued`] counts them.
    pub gate_queued: Option<u32>,
}

/// Replaces the Home tab's live sections; the Home tab draws them from the next paint on. Each call adds one
/// token-rate sample while a lane runs. The samples start again when none of the last feed's lanes still runs.
pub fn set_home_data(data: HomeData) {
    let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    let mut rates = live.take().filter(|old| old.data.same_run(&data)).map(|old| old.rates).unwrap_or_default();
    if data.running().next().is_some() {
        if rates.len() == RATE_SAMPLES {
            rates.pop_front();
        }
        rates.push_back(data.run_tok_s().unwrap_or(0));
    }
    *live = Some(HomeFeed { data, rates });
}

/// Drops the background job rows the feed last sent. Once the feed is lost they are no longer live, so RUNNING stops
/// listing them until the feed answers.
pub fn clear_home_jobs() {
    let mut live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(feed) = live.as_mut() {
        feed.data.jobs.clear();
    }
}

/// A cost cell in the panel's own cost rule; `-` when the cost is not known.
pub(crate) fn cost_text(micros: Option<u64>) -> String {
    micros.map_or_else(|| "-".to_owned(), |micros| super::usage::cost_text(micros as f64 / 1_000_000.0))
}

/// The Home sections the host last published, for a tab that draws part of them (the Devices tab's
/// queue box). None until a host sets some.
pub(crate) fn live_data() -> Option<HomeData> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner).as_ref().map(|live| live.data.clone())
}

/// The percent of the body the tree half takes now.
fn tree_percent() -> u16 {
    SPLIT.with(|split| SPLITS[split.get() % SPLITS.len()])
}

/// Steps the split to the next preset: 50, 33, 67, then 50 again.
pub(super) fn cycle_split() {
    SPLIT.with(|split| split.set((split.get() + 1) % SPLITS.len()));
}

/// The Home body: the live tab strip, the top half painted from the published sections, then the live Agents
/// tree in the bottom half, or the open chat in its place. A short body paints the condensed top half, whose
/// overflowing QUEUE list scrolls. The top half paints once, full width, whether a chat is open or split: only the
/// AGENTS area under its rule changes. With the split on, that area's last row holds the split hint or notice.
pub(super) fn render(frame: &mut Frame<'_>, area: Rect, active: usize) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let share = usize::from(tree_percent());
    let live = LIVE.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let chat = lane_detail::is_open();
    crate::mock_design::paint_docked_head(frame, area, active);
    let body = crate::ui::redesign::body_area(area);
    let docked = LIST.with(|cell| {
        let mut state = cell.borrow_mut();
        // An open chat keeps CHAT_MIN tree rows, so its message box has rows whichever way the split is set.
        let floor = if chat { CHAT_MIN } else { TREE_MIN };
        let painted = crate::mock_design::paint_docked_body(frame, body, live.as_ref(), share, floor, &mut state.scroll);
        state.rect = painted.list;
        state.total = painted.list_total;
        painted
    });
    // The tree's rows are mapped again only when the tree paints below; no row of the last paint stays clickable.
    super::agents::forget_rows();
    let tree = docked.tree;
    // With the setting off Home draws no footer.
    let footer = crate::ui::config::agents_chat_split_footer(body.width, chat)
        .filter(|_| crate::ui::config::agents_chat_split_enabled());
    if let Some(text) = footer.as_deref()
        && tree.height > 0
    {
        lane_detail::draw_footer_hint(frame, Rect { y: tree.bottom() - 1, height: 1, ..tree }, text);
    }
    let rest = Rect { height: tree.height.saturating_sub(u16::from(footer.is_some())), ..tree };
    if rest.height == 0 {
        // No row is left for an open chat, and one nobody can see must not keep taking keys.
        lane_detail::close();
        return;
    }
    if lane_detail::draw_split(frame, rest, |frame, half| super::agents::draw_tree_below_head(frame, half, true)) {
        if let Some(rows) = super::agents::rows_on_screen() {
            crate::mock_design::paint_agents_rule(frame.buffer_mut(), tree, share, true, rows);
        }
        return;
    }
    lane_detail::focus_agents_tree(false);
    let top = Rect { height: tree.y - area.y, ..area };
    if lane_detail::draw(frame, rest, Some(top)) {
        return;
    }
    paint_tree(frame, rest, tree, docked.condensed, share);
}

/// Paints the Agents tree into `list`, the rows under the AGENTS rule, and repaints that rule above `tree`, the full-width
/// area under it, with the rows on screen.
fn paint_tree(frame: &mut Frame<'_>, list: Rect, tree: Rect, condensed: bool, share: usize) {
    if condensed {
        super::agents::draw_tree_below_head(frame, list, true);
    } else {
        super::agents::draw_tree(frame, list);
    }
    if let Some(rows) = super::agents::rows_on_screen() {
        crate::mock_design::paint_agents_rule(frame.buffer_mut(), tree, share, condensed, rows);
    }
}

/// Runs one Agents tree key or wheel turn. In Home's split the lane the cursor lands on opens beside the list, and focus
/// stays on the list; a heading or batch leaves the open chat as it is.
fn move_tree(turn: impl FnOnce() -> bool) -> bool {
    if !lane_detail::agents_chat_is_split() {
        return turn();
    }
    let before = super::agents::cursor_lane_live().map(|(lane, _)| lane);
    let moved = turn();
    if moved
        && let Some((lane, _)) = super::agents::cursor_lane_live()
        && before.as_deref() != Some(lane.as_str())
    {
        lane_detail::peek(&lane, true);
        // A wheel turn over the list while the message box has the keys brings them back to the list.
        lane_detail::focus_agents_tree(true);
    }
    moved
}

/// Moves the scrolling list one row down (`up` false) or up (`up` true) while it overflows, using the rect height
/// less its heading as the viewport. Says whether the list took the step.
fn list_step(up: bool) -> bool {
    LIST.with(|cell| {
        let mut state = cell.borrow_mut();
        let viewport = usize::from(state.rect.height).saturating_sub(1);
        let total = state.total;
        if state.rect.height == 0 || total <= viewport {
            return false;
        }
        state.scroll.scroll_by(if up { -1 } else { 1 }, total, viewport);
        true
    })
}

/// The Home tab's keys: `s` steps the split, `J`/`K` scroll the QUEUE list while it overflows, Enter on a live lane
/// or a standing chat row opens its chat (`lane_detail::open`), and every other key is the Agents tab's own (the shared
/// selection tree's j/k/PgUp/PgDn/g/G and its expand and collapse keys).
pub(super) fn handle_key(key: KeyCode) -> bool {
    match key {
        KeyCode::Char('s') => {
            cycle_split();
            true
        }
        KeyCode::Char('J') if list_step(false) => true,
        KeyCode::Char('K') if list_step(true) => true,
        KeyCode::Char('g') => move_tree(|| super::agents::jump_to_end(false)),
        KeyCode::Char('G') => move_tree(|| super::agents::jump_to_end(true)),
        // Enter opens a live lane's chat in the bottom half and does nothing on a settled lane, but in the split it opens any
        // lane, so the message box takes the keys; a standing chat row opens its chat too. A heading or a batch folds, as does
        // a live Frank unit in `frank --tab`, which installs no chat view.
        KeyCode::Enter => match super::agents::cursor_lane_live() {
            Some((lane, live)) if live || lane_detail::agents_chat_is_split() => {
                lane_detail::enter(&lane);
                lane_detail::is_open() || super::agents::handle_key(key)
            }
            Some(_) => true,
            None => move_tree(|| super::agents::handle_key(key)),
        },
        _ => move_tree(|| super::agents::handle_key(key)),
    }
}

/// The wheel over the Home tab: scrolls the QUEUE list by `rows` when it overflows and the pointer is inside its
/// painted rect; otherwise moves the Agents tree's selection as the wheel does. With a chat open the tree is on screen only
/// in the split's left half, so only a turn over that half moves it; any other turn over the top rows is not taken then.
pub(super) fn handle_wheel(up: bool, at: Option<Position>, rows: usize) -> bool {
    if let Some(at) = at {
        let hit = LIST.with(|cell| {
            let mut state = cell.borrow_mut();
            let viewport = usize::from(state.rect.height).saturating_sub(1);
            let total = state.total;
            if state.rect.height == 0 || total <= viewport || !state.rect.contains(at) {
                return false;
            }
            let delta = isize::try_from(rows).unwrap_or(isize::MAX);
            state.scroll.scroll_by(if up { -delta } else { delta }, total, viewport);
            true
        });
        if hit {
            return true;
        }
    }
    let over_tree = match (at, lane_detail::agents_split_regions()) {
        (Some(at), Some((tree, _))) => tree.contains(at),
        _ => false,
    };
    (!lane_detail::is_open() || over_tree) && move_tree(|| super::agents::handle_wheel(up))
}
