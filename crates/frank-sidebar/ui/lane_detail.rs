//! The read-only session view the panel shows in the Agents body, in Home's bottom half or in the Inbox body.
//! The panel loop holds only this trait; frank-chat installs the implementation,
//! because the transcript code lives above this crate.

use std::cell::{Cell, RefCell};
use std::time::Duration;

use crossterm::event::{KeyEvent, MouseEvent};
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::{column, config, kit, strip, tabs};

pub trait AgentDetail {
    /// Enter on an Agents row: the tiles become this one lane and the view shows. Always succeeds: the implementer paints a placeholder when the lane has no transcript yet.
    fn open(&mut self, lane: &str);
    /// Add `lane` as a tile and show the tiles; a lane already tiled takes focus.
    fn tile(&mut self, lane: &str);
    /// Show `lane`, where the list's cursor landed beside the chat: the tiles added with `tile` stay, and the one shown
    /// for an earlier row gives way to it. `passing` is true for a cursor move and false for Enter: a row only passed
    /// over does not count as opened.
    fn peek(&mut self, lane: &str, passing: bool);
    /// Drop `lane`'s tile; the other tiles keep their drafts and places. The view hides when no tile is left.
    fn untile(&mut self, lane: &str);
    /// Hide the view; the tiles stay held, each with its unsent draft.
    fn close(&mut self);
    fn is_open(&self) -> bool;
    /// Bracketed paste while open: the composer takes the text.
    fn paste(&mut self, text: &str);
    /// A key while open: the chat takes the keys it binds and the composer takes text. Returns true when consumed.
    fn key(&mut self, key: &KeyEvent) -> bool;
    /// The draft the last key asked to open in the external editor; taken once.
    fn take_edit(&mut self) -> Option<String>;
    /// The root session a `/tab` the composer sent asks the chat to open in a new tab; taken once.
    fn take_tab(&mut self) -> Option<String>;
    /// Whether the program a composer `/tab` started; the draft clears only when it did.
    fn tab_started(&mut self, started: bool);
    /// The editor's text replaces that draft, or its error shows as the tile's notice.
    fn edited(&mut self, edited: Result<String, String>);
    /// One mouse wheel turn, scrolling `rows` rows.
    fn wheel(&mut self, up: bool, rows: usize);
    /// A left press, drag or release. A press on a tile focuses it and the tile keeps the mouse until the
    /// release. Returns true when a tile took the event.
    fn mouse(&mut self, mouse: &MouseEvent) -> bool;
    /// On each paint (about every 250 ms when idle, every frame while text is revealed): re-read the
    /// transcript when its file changed and move the reveal of live text one frame.
    fn tick(&mut self);
    /// How long the panel loop may wait before the next paint while a lane chat reveals or streams
    /// text; `None` when nothing moves.
    fn frame_wait(&mut self) -> Option<Duration>;
    /// Paint the lane view into its host's full body or the right pane of the Agents body.
    fn draw(&mut self, frame: &mut Frame<'_>, area: Rect);
}

thread_local! {
    static DETAIL: RefCell<Option<Box<dyn AgentDetail>>> = const { RefCell::new(None) };
    /// The area above Home's open detail in the last paint. Agents has its own split regions.
    static TREE: Cell<Option<Rect>> = const { Cell::new(None) };
    /// The two panes actually painted by Agents or Home, including their title rows and excluding the divider.
    static AGENTS_SPLIT: Cell<Option<(Rect, Rect)>> = const { Cell::new(None) };
    /// Which pane takes the sidebar's keys when both are visible. Opening a lane starts in chat.
    static AGENTS_TREE_FOCUS: Cell<bool> = const { Cell::new(false) };
    /// The standalone panel has no docked root composer to take the keys.
    static STANDALONE: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn set_standalone() {
    STANDALONE.set(true);
}

pub fn set_agent_detail(detail: Box<dyn AgentDetail>) {
    DETAIL.with(|slot| *slot.borrow_mut() = Some(detail));
}

/// Whether the tab with the native body `id` draws the open view: Agents, Home (its bottom half) and classic's
/// Inbox. Under redesign the Work tab keeps the `inbox` id and never draws the view, so it does not host it.
pub(crate) fn hosted_by(id: &str) -> bool {
    matches!(id, "agents" | "home") || (id == "inbox" && !super::strip::is_redesign())
}

pub fn is_open() -> bool {
    DETAIL.with(|slot| slot.borrow().as_ref().is_some_and(|d| d.is_open()))
}

pub fn open(lane: &str) {
    DETAIL.with(|slot| {
        if let Some(d) = slot.borrow_mut().as_mut() {
            AGENTS_TREE_FOCUS.set(false);
            d.open(lane);
        }
    });
}

pub fn tile(lane: &str) {
    DETAIL.with(|slot| {
        if let Some(d) = slot.borrow_mut().as_mut() {
            AGENTS_TREE_FOCUS.set(false);
            d.tile(lane);
        }
    });
}

/// The list's cursor landed on `lane` beside the open chat: the chat shows it and the list keeps the keys.
pub(crate) fn peek(lane: &str, passing: bool) {
    DETAIL.with(|slot| {
        if let Some(d) = slot.borrow_mut().as_mut() {
            d.peek(lane, passing);
        }
    });
}

/// Enter on an agent's row, which gives the message box the keys. In Home's painted split the chat already stands beside
/// the list, so the tiles added with `tile` stay; elsewhere the view opens on this one lane.
pub fn enter(lane: &str) {
    if home_split_tab() && agents_chat_is_split() {
        peek(lane, false);
        focus_agents_tree(false);
    } else {
        open(lane);
    }
}

pub fn untile(lane: &str) {
    DETAIL.with(|slot| {
        if let Some(d) = slot.borrow_mut().as_mut() {
            d.untile(lane);
            if !d.is_open() {
                clear_agents_split_regions();
            }
        }
    });
}

pub fn close() {
    clear_agents_split_regions();
    AGENTS_TREE_FOCUS.set(false);
    DETAIL.with(|slot| {
        if let Some(d) = slot.borrow_mut().as_mut() {
            d.close();
        }
    });
}

/// Clears stale split hit regions before a paint (including a hidden or Rows-face panel).
pub(crate) fn clear_agents_split_regions() {
    AGENTS_SPLIT.set(None);
}

/// Whether the shown tab lays out the lane view beside its tree: Agents, and Home, whose AGENTS area under its rule takes
/// the split. The split's key, pane focus and regions all share this check.
pub fn agents_split_tab() -> bool {
    matches!(strip::native_id_at(crate::active()), Some("agents" | "home"))
}

/// Whether the shown tab is Home with `panel.agentsChatSplit` on, so a lane opened or tiled from its tree stays on
/// Home. The preference decides, not the last paint: in a panel too narrow to split, the chat fills Home's AGENTS area
/// under its rule.
pub fn home_split_tab() -> bool {
    strip::native_id_at(crate::active()) == Some("home") && config::agents_chat_split_enabled()
}

pub(crate) fn agents_split_regions() -> Option<(Rect, Rect)> {
    let regions = AGENTS_SPLIT.get()?;
    (agents_split_tab() && config::agents_chat_split_enabled()).then_some(regions)
}

/// Whether the last paint split the Agents body and the active Agents tab still has splitting enabled.
pub fn agents_chat_is_split() -> bool {
    agents_split_regions().is_some()
}

/// Whether the last Agents paint split the body and the tree is the selected keyboard pane. The caller
/// still owns overall panel focus. This does not borrow the detail, so its painter can also read it.
pub fn agents_tree_focused() -> bool {
    AGENTS_TREE_FOCUS.get() && agents_split_regions().is_some()
}

pub(crate) fn focus_agents_tree(tree: bool) {
    AGENTS_TREE_FOCUS.set(tree);
}

/// Switches between painted Agents panes. The host resolves the panel focus binding first.
pub fn focus_agents_chat_pane() -> bool {
    if agents_split_regions().is_none() {
        return false;
    }
    focus_agents_tree(!agents_tree_focused());
    true
}

/// Escape in the chat half of Home's split moves focus to the list beside it and returns true, so the chat stays open.
/// False otherwise: Escape on the list and on every other tab is the host's. It reads only the cells, since the caller may
/// hold the detail.
pub fn focus_agents_list_from_chat() -> bool {
    if !home_split_tab() || agents_split_regions().is_none() || agents_tree_focused() {
        return false;
    }
    focus_agents_tree(true);
    true
}

pub fn key(key: &KeyEvent) -> bool {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => {
            let taken = d.key(key);
            if !d.is_open() {
                clear_agents_split_regions();
            }
            taken
        }
        _ => false,
    })
}

pub fn take_edit() -> Option<String> {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => d.take_edit(),
        _ => None,
    })
}

pub fn take_tab() -> Option<String> {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => d.take_tab(),
        _ => None,
    })
}

pub fn tab_started(started: bool) {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => d.tab_started(started),
        _ => {}
    });
}

pub fn edited(edited: Result<String, String>) {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => d.edited(edited),
        _ => {}
    });
}

pub fn paste(text: &str) {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => d.paste(text),
        _ => {}
    });
}

pub fn wheel(up: bool, rows: usize) {
    DETAIL.with(|slot| {
        if let Some(d) = slot.borrow_mut().as_mut()
            && d.is_open() {
                d.wheel(up, rows);
            }
    });
}

pub fn mouse(mouse: &MouseEvent) -> bool {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => d.mouse(mouse),
        _ => false,
    })
}

/// Whether the tree beside the open view painted the cell at `column`, `row` in its last paint.
pub fn tree_covers(column: u16, row: u16) -> bool {
    TREE.with(|tree| tree.get().is_some_and(|area| area.contains(Position::new(column, row))))
}

pub fn tick() {
    DETAIL.with(|slot| {
        if let Some(d) = slot.borrow_mut().as_mut()
            && d.is_open() {
                d.tick();
            }
    });
}

/// The open detail's `AgentDetail::frame_wait`; `None` when no detail is open.
pub fn frame_wait() -> Option<Duration> {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => d.frame_wait(),
        _ => None,
    })
}

/// Paints the split when `panel.agentsChatSplit` is on, a chat is open and `body` is wide enough: `draw_left` paints the
/// left pane (the Agents tree, or Home's list) under its title row, a divider sits beside it, and the open chat takes the
/// right pane, also under its title. A split never builds a new tree or replaces the open detail. The rectangles used by
/// input are the ones this frame painted. False, painting nothing, otherwise: the caller paints the body whole.
pub(crate) fn draw_split<F: FnMut(&mut Frame<'_>, Rect)>(frame: &mut Frame<'_>, body: Rect, mut draw_left: F) -> bool {
    if body.width < 3 || body.height <= 1 || !config::agents_chat_split_at(body.width) || !is_open() {
        return false;
    }
    let left = (body.width - 1) / 2;
    let tree = Rect { width: left, ..body };
    let divider = Rect { x: tree.right(), width: 1, ..body };
    let chat = Rect { x: divider.right(), width: body.width - left - 1, ..body };
    AGENTS_SPLIT.set(Some((tree, chat)));
    let holds_keys = STANDALONE.get() || crate::focused();
    let tree_has_keys = holds_keys && agents_tree_focused();
    let chat_has_keys = holds_keys && !tree_has_keys;
    draw_pane_title(frame, tree, "Agents", tree_has_keys);
    draw_pane_title(frame, chat, "Lane chat", chat_has_keys);
    column::draw_divider(frame, divider, false);
    draw_left(frame, below_title(tree));
    draw(frame, below_title(chat), None);
    true
}

/// The shared Agents body, which Home's body uses too. Only the left pane's painter differs: the Agents tree, or Home's
/// feed and tree. A hint or notice takes the body's last row.
pub(crate) fn draw_agents<F: FnMut(&mut Frame<'_>, Rect)>(
    frame: &mut Frame<'_>,
    area: Rect,
    mut draw_left: F,
) {
    let mut body = area;
    if let Some(hint) = config::agents_chat_split_hint().filter(|_| area.height > 1) {
        body.height -= 1;
        draw_footer_hint(frame, Rect { y: body.bottom(), height: 1, ..area }, &hint);
    }
    if draw_split(frame, body, &mut draw_left) {
        return;
    }
    // A one-pane lane view owns the keys again, including when it later regains room for the tree.
    focus_agents_tree(false);
    if draw(frame, body, None) {
        tabs::agents::forget_rows();
    } else {
        draw_left(frame, body);
    }
}

/// Paints the footer `hint` on `row`, the last line of the body it sits under.
pub(crate) fn draw_footer_hint(frame: &mut Frame<'_>, row: Rect, hint: &str) {
    frame.render_widget(Paragraph::new(kit::clip(hint, usize::from(row.width))).style(column::divider_style(false)), row);
}

fn below_title(area: Rect) -> Rect {
    Rect { y: area.y + 1, height: area.height - 1, ..area }
}

fn draw_pane_title(frame: &mut Frame<'_>, area: Rect, title: &str, focused: bool) {
    let label = if focused {
        match config::agents_chat_split_focus_hint() {
            Some(hint) => format!("▶ {title} · {hint}"),
            None => format!("▶ {title}"),
        }
    } else {
        title.to_owned()
    };
    let style = column::divider_style(focused);
    let style = if focused { style.add_modifier(Modifier::BOLD) } else { style };
    frame.render_widget(Paragraph::new(kit::clip(&label, usize::from(area.width))).style(style), Rect { height: 1, ..area });
}

/// True when an open detail painted `area`; the caller paints its normal body otherwise. `tree` is the area of
/// Home's top rows whose wheel turns do not belong to its detail, recorded for `tree_covers`.
pub fn draw(frame: &mut Frame<'_>, area: Rect, tree: Option<Rect>) -> bool {
    DETAIL.with(|slot| match slot.borrow_mut().as_mut() {
        Some(d) if d.is_open() => {
            d.draw(frame, area);
            TREE.with(|cell| cell.set(tree));
            true
        }
        _ => false,
    })
}

