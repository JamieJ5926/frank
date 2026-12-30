use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use frank_archive::usage;
use frank_session::session::SessionListing;
use frank_settings::panel::{PanelDesign, PanelTab};
use frank_tools::todo::phase_views;
use frank_panel::tabs::agents::subscribe::Selected;
use frank_panel::tabs::agents::{agent_name, duration_or_dash, has_where_runs, row_target, wait_reason};
use frank_panel::tabs::providers;
use frank_panel::tabs::{ColumnFace, LaneView, Registry, TabSource, TabViews};
use frank_tui::fx::{FxConfig, FxRunner, FxSurface};
use frank_tui_chat::chat::panel::HudAgent;
use frank_tui_chat::chat::{HudPlace, IssueShape};
use frank_types::LaneState;
use tokio::sync::Notify;
use frank_panel_wire::{
    CredentialInfo, ExtensionsView, ProviderInfo, SubagentState, TodoItemStatus, TodoPhaseView,
};
use ratatui::layout::Rect;

use super::super::arrow_target::ArrowTarget;
use super::super::look_map;
use super::*;
use crate::refresh::PanelSnapshot;
use frank_panel_wire::{InboxView, MailView};
#[path = "hud_wire.rs"]
mod hud_wire;
use hud_wire::{hud_inbox, hud_mail};

/// The side panel on the chat screen, selecting and scrolling by registry index. `reset` keeps its
/// mode, tabs and selected tab and drops its live effects.
#[derive(Debug, Clone)]
pub struct Sidebar {
    pub mode: PanelMode,
    /// The requested docked column width; the painter clamps it to the screen.
    pub cols: u16,
    /// Whether the docked column shows wide: old Frank's wider column, on its wide-toggle key.
    pub wide: bool,
    /// Where plain arrow keys go: old Frank's one cell, not a second focus flag.
    pub arrows: ArrowTarget,
    /// The first visible row of each HUD tab, indexed by registry index. The docked column paints
    /// from old Frank's own per-tab scroll, not from this.
    hud_scroll: Vec<usize>,
    /// Whether a mouse drag is resizing the docked column.
    pub dragging: bool,
    /// The docked width the last drag set, or the one a restore brought back; saved as `dockCols`.
    pub dock_cols: Option<u16>,
    /// Whether a press on the transcript scrollbar is held, so a drag keeps scrolling in any column.
    pub bar_grab: bool,
    /// The view state the panel's tabs keep between paints: the Agents tab's collapsed roles and
    /// cursor, the Settings filter and cursor, and the Hooks cursor.
    pub views: TabViews,
    /// The chat's animations, one slot per surface, under the `panel.motion` and `panel.fxFrameMs`
    /// settings and the `fx` table. `reset` drops its live effects and keeps the settings.
    fx: FxRunner,
    /// The start-up effect plays from the first painted frame, not from construction: the chat can
    /// spend longer than the effect lasts connecting to the daemon before it paints.
    startup_pending: bool,
    /// Registry indices, in strip order.
    enabled: Vec<usize>,
    /// The selected tab's position in `enabled`.
    selected: usize,
    registry: Registry,
    /// The live `panel.design`: the one value the registry is built from, set at start-up and by
    /// `set_panel_design` when the settings reload.
    pub design: PanelDesign,
    /// Set by `set_panel_design` when `design` changed, until `sync_document` rebuilds the registry from it.
    design_stale: bool,
    /// The row count the last paint drew for the selected tab, so `nudge_row` stops at its last row.
    rows_seen: Cell<usize>,
    /// Whether the Lanes tab shows its lanes as a tree rather than a flat list.
    pub lanes_tree: bool,
    /// The selected HUD tab index in the HUD tabs list.
    hud_selected_tab: usize,
    /// The modes Ctrl-B and `/panel` step through, from `panel.cycle`.
    pub cycle: Vec<PanelMode>,
    /// The HUD place a key or a drag set this session; `None` takes `panel.hudPlace`.
    pub hud_place: Option<HudPlace>,
    /// The HUD width a key or a drag set this session, in cells; `None` takes `panel.hudCols`.
    pub hud_cols: Option<usize>,
    /// The HUD grab in progress, from a press on the card until its release.
    pub hud_gesture: Option<HudGesture>,
    /// Ids of the inbox items and mail rows the Inbox tab has shown and then left since the last /resume or /new. Any other open item or mail row is unread.
    /// A `RefCell` because the paint path holds the registry borrow of this struct while it records them.
    pub inbox_seen: RefCell<HashSet<String>>,
    /// Whether the last inbox publish drew the Inbox tab. The rows it drew are seen when the tab stops.
    pub inbox_showing: Cell<bool>,
    /// The tab a restart restored before the registry held it. An extension publishes its tab after the chat
    /// starts, so `sync` selects this one once the registry first holds it.
    restored_tab: Option<String>,
    /// Set by `restore` until the column shows the restored tab. The column stores a strip index that the
    /// tab order sets, so the tab is pushed once that order is set, and the column is not read back before.
    restored_column: Cell<bool>,
    /// The column's tab label the restart carried, pushed into the column with `restored_column`.
    restored_label: RefCell<Option<String>>,
    /// Ids select_id reached outside panel.tabs. enable keeps them enabled for the life of the chat.
    reached: Vec<String>,
}

/// The Ctrl-B cycle `panel.cycle` defaults to: min, dock, pop, then back to min.
pub const DEFAULT_CYCLE: [PanelMode; 3] = [PanelMode::Strip, PanelMode::Docked, PanelMode::Popup];

/// The narrowest the HUD card takes, in cells, and the step a widen or narrow key moves it.
const HUD_MIN_COLS: usize = 12;
const HUD_STEP: usize = 4;

/// The HUD width the screen allows: at least `HUD_MIN_COLS`, at most the `screen` columns.
fn hud_clamp(cols: usize, screen: u16) -> usize {
    cols.max(HUD_MIN_COLS).min(usize::from(screen))
}

/// What a press on the HUD card grabbed: `Edge` resizes it, `Body` moves it once `Moved` by a drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudGesture {
    Edge,
    Body,
    Moved,
}

impl Sidebar {
    pub fn new(
        mode: PanelMode,
        cols: u16,
        cycle: Vec<PanelMode>,
        config: FxConfig,
        tabs: &[String],
        start_tab: &str,
        design: PanelDesign,
    ) -> Self {
        let registry = Registry::build(design, &[]);
        let mut sidebar = Self {
            mode,
            cols,
            wide: false,
            arrows: ArrowTarget::Chat,
            hud_scroll: vec![0; registry.len()],
            dragging: false,
            dock_cols: None,
            bar_grab: false,
            views: TabViews::default(),
            fx: FxRunner::new(config),
            startup_pending: true,
            lanes_tree: false,
            enabled: Vec::new(),
            selected: 0,
            registry,
            design,
            design_stale: false,
            rows_seen: Cell::new(0),
            hud_selected_tab: 0,
            cycle,
            hud_place: None,
            hud_cols: None,
            hud_gesture: None,
            inbox_seen: RefCell::new(HashSet::new()),
            inbox_showing: Cell::new(false),
            restored_tab: None,
            restored_column: Cell::new(false),
            restored_label: RefCell::new(None),
            reached: Vec::new(),
        };
        // Under redesign the start tab resolves against the registry (the set enable shows), else index 0; under classic, against `tabs`.
        let redesign = matches!(sidebar.registry.design(), PanelDesign::Redesign);
        let selected = (redesign || tabs.iter().any(|id| id == start_tab))
            .then(|| sidebar.registry.position(start_tab))
            .flatten()
            .or_else(|| (!redesign).then(|| tabs.iter().find_map(|id| sidebar.registry.position(id))).flatten())
            .unwrap_or(0);
        sidebar.enable(tabs, selected);
        sidebar
    }

    /// The HUD opens on `start_tab` when `hud_tabs` names it, else on its first tab.
    pub fn start_hud_tab(&mut self, start_tab: &str, hud_tabs: &[String]) {
        // The HUD draws only the tabs the registry resolves, so the start tab's index counts those.
        let mut drawn = hud_tabs.iter().filter(|id| self.registry.position(id).is_some());
        self.hud_selected_tab = drawn.position(|id| id == start_tab).unwrap_or(0);
    }

    /// Drops the live effects for a session change and keeps the settings.
    pub fn clear_fx(&mut self) {
        self.fx.clear();
    }

    /// Forgets which inbox items and mail rows the Inbox tab has shown, so they are unread again.
    pub fn clear_inbox_seen(&self) {
        self.inbox_seen.borrow_mut().clear();
    }

    /// Marks the open inbox items and mail rows the Inbox tab showed as seen once it stops showing them.
    /// A row that arrives while the tab is drawn stays unread until the tab is left.
    fn see_inbox(&self, shown: bool, inbox: Option<&InboxView>, mail: Option<&MailView>) {
        if self.inbox_showing.get() && !shown {
            self.inbox_seen.borrow_mut().extend(
                inbox
                    .iter()
                    .flat_map(|view| view.items.iter().map(|line| line.id.clone()))
                    .chain(
                        mail.iter()
                            .flat_map(|view| view.items.iter().map(|row| row.id.clone())),
                    ),
            );
        }
        self.inbox_showing.set(shown);
    }

    /// `see_inbox`, then sets each row's `read` flag, which draws its dot and rail, from the seen set.
    /// The Inbox tab and the docked column both read through it.
    pub fn mark_inbox_read(
        &self,
        shown: bool,
        inbox: &mut Option<InboxView>,
        mail: &mut Option<MailView>,
    ) {
        self.see_inbox(shown, inbox.as_ref(), mail.as_ref());
        let seen = self.inbox_seen.borrow();
        for view in inbox.iter_mut() {
            for line in view.items.iter_mut() {
                line.read = Some(seen.contains(&line.id));
            }
        }
        for view in mail.iter_mut() {
            for row in view.items.iter_mut() {
                row.read = Some(seen.contains(&row.id));
            }
        }
    }

    /// Starts `surface`'s effect anchored to `anchor`: an entry index for the transcript surfaces,
    /// a tab index for `TabSwitch`, `None` for the surfaces that paint over a fixed place.
    pub fn fx_trigger(&mut self, surface: FxSurface, anchor: Option<usize>) {
        self.fx.trigger_on(surface, anchor);
    }

    /// Ends `surface`'s effect, which is how a looping one stops.
    pub fn fx_stop(&mut self, surface: FxSurface) {
        self.fx.stop(surface);
    }

    /// Takes the runner out for the draw closure, which cannot borrow the sidebar while the screen
    /// borrows the state. `fx_put` gives it back.
    pub fn fx_take(&mut self) -> FxRunner {
        if std::mem::take(&mut self.startup_pending) {
            self.fx.trigger(FxSurface::Startup);
        }
        std::mem::take(&mut self.fx)
    }

    pub fn fx_put(&mut self, fx: FxRunner) {
        self.fx = fx;
    }

    /// Takes the runner the starting frame ran, so its startup effect carries on into the chat's first
    /// frame and does not start again.
    pub fn fx_adopt(&mut self, fx: FxRunner) {
        self.fx = fx;
        self.startup_pending = false;
    }

    /// Replaces the animation settings after a theme or settings reload.
    pub fn fx_set_config(&mut self, config: FxConfig) {
        self.fx.set_config(config);
    }

    /// Changes the panel's mode and starts its effect: the open effect when it leaves closed, the
    /// close effect when it goes closed, and the open effect again when it moves between the strip,
    /// the dock and the popup, so the new rect sweeps in.
    pub fn set_mode(&mut self, mode: PanelMode) {
        match (self.mode == PanelMode::Closed, mode == PanelMode::Closed) {
            (true, false) => self.fx.trigger_on(FxSurface::PanelOpen, None),
            (false, true) => self.fx.trigger_on(FxSurface::PanelClose, None),
            (false, false) if mode != self.mode => self.fx.trigger_on(FxSurface::PanelOpen, None),
            _ => {}
        }
        if mode == PanelMode::Closed {
            self.arrows = ArrowTarget::Chat;
        }
        self.mode = mode;
    }

    /// The mode Ctrl-B and a bare `/panel` move to: the next listed mode after the current one, or
    /// the first listed mode when the current one is not listed.
    pub fn next_mode(&self) -> PanelMode {
        match self.cycle.iter().position(|mode| *mode == self.mode) {
            Some(at) => self.cycle[(at + 1) % self.cycle.len()],
            None => self.cycle[0],
        }
    }

    /// Moves the HUD card to the next place in `app.chat.hudPlace`'s cycle, from the place in effect,
    /// which is `default` until a key or a drag sets one: float, right, top, bottom, then float.
    pub fn hud_cycle_place(&mut self, default: HudPlace) {
        self.hud_place = Some(match self.hud_place.unwrap_or(default) {
            HudPlace::Float => HudPlace::Right,
            HudPlace::Right => HudPlace::Top,
            HudPlace::Top => HudPlace::Bottom,
            HudPlace::Bottom => HudPlace::Float,
        });
    }

    /// Steps the HUD width four cells wider or narrower than the width in effect, which is `default`
    /// until a key or a drag sets one, within the screen's `screen` columns.
    pub fn hud_step(&mut self, wider: bool, default: u16, screen: u16) {
        let current = self.hud_cols.unwrap_or(usize::from(default));
        let cols = if wider {
            current.saturating_add(HUD_STEP)
        } else {
            current.saturating_sub(HUD_STEP)
        };
        self.hud_cols = Some(hud_clamp(cols, screen));
    }

    /// A left press on the HUD card at `column`. Its leftmost column grabs the resize edge; any other
    /// cell grabs the body, which moves the card only once it is dragged.
    pub fn hud_press(&mut self, card: Rect, column: u16) {
        self.hud_gesture = Some(if column == card.x {
            HudGesture::Edge
        } else {
            HudGesture::Body
        });
    }

    /// The pointer dragged to `column` during a HUD grab. The edge sets the width to the card's right
    /// edge less the pointer column, within the `screen` columns; a dragged body is marked moved.
    pub fn hud_drag(&mut self, card: Rect, column: u16, screen: u16) {
        match self.hud_gesture {
            Some(HudGesture::Edge) => {
                self.hud_cols = Some(hud_clamp(
                    usize::from(card.right().saturating_sub(column)),
                    screen,
                ));
            }
            Some(HudGesture::Body) => self.hud_gesture = Some(HudGesture::Moved),
            _ => {}
        }
    }

    /// The left button came up at (`column`, `row`) on a `screen`. Ends the HUD grab; a body that was
    /// dragged lands at the place its release cell names.
    pub fn hud_release(&mut self, screen: Rect, column: u16, row: u16) {
        if let Some(HudGesture::Moved) = self.hud_gesture.take() {
            let right_third = column >= screen.width.saturating_mul(2) / 3;
            let top_half = row < screen.height / 2;
            self.hud_place = Some(match (right_third, top_half) {
                (true, true) => HudPlace::Float,
                (true, false) => HudPlace::Right,
                (false, true) => HudPlace::Top,
                (false, false) => HudPlace::Bottom,
            });
        }
    }

    /// Flips the docked column between its own width and old Frank's wide one.
    pub fn toggle_wide(&mut self) {
        self.wide = !self.wide;
    }

    /// When the chat should paint next for a live effect. `None` when none is live or motion is
    /// off, which arms no timer: an idle chat wakes for nothing.
    pub fn next_tick(&mut self) -> Option<Instant> {
        self.fx.next_tick(Instant::now())
    }

    /// Takes the registry the caller built from the document's extension tabs and converges the
    /// selection: a new id appends to `enabled` where the settings allow it, a tab that left the
    /// registry drops out, and a selected tab that left falls back to the first enabled tab. Every
    /// tab keeps its own scroll. A restored tab waits for the registry to hold it. Calling it twice with the
    /// same settings and document changes nothing.
    pub fn sync(&mut self, tabs: &[String], registry: Registry) {
        let selected = self.selected();
        let old = std::mem::replace(&mut self.registry, registry);
        let carry = |slots: &[usize]| -> Vec<usize> {
            self.registry
                .ids()
                .map(|id| {
                    old.position(id)
                        .and_then(|at| slots.get(at).copied())
                        .unwrap_or(0)
                })
                .collect()
        };
        let hud_scroll = carry(&self.hud_scroll);
        self.hud_scroll = hud_scroll;
        self.sync_agents_cursor();
        self.enable(tabs, selected);
        if let Some(id) = self.restored_tab.take() {
            self.select_id(&id);
            if self.selected_id() != id {
                self.restored_tab = Some(id);
            }
        }
    }

    /// Stores the design a settings reload read. The next `sync_document` rebuilds the registry from it;
    /// the same design as the stored one changes nothing. Returns whether a different design was stored.
    pub fn set_panel_design(&mut self, design: PanelDesign) -> bool {
        let changed = self.design != design;
        if changed {
            self.design = design;
            self.design_stale = true;
        }
        changed
    }

    /// Rebuilds the registry when `extensions` publishes different tabs, or a changed title, than the registry holds,
    /// or when `set_panel_design` changed the design, so
    /// a publish that changes nothing leaves the sidebar alone. An extension that loaded gains its
    /// tab here, and one that unloaded loses it.
    pub fn sync_document(
        &mut self,
        tabs: &[String],
        extensions: Option<&ExtensionsView>,
    ) {
        let published = extensions.map_or(&[][..], |view| view.tabs.as_slice());
        let head = self.registry.head();
        let same = self.registry.len() == head + published.len()
            && published
                .iter()
                .zip(self.registry.ids().skip(head))
                .enumerate()
                .all(|(index, (tab, id))| {
                    tab.id.as_str() == id
                        && self.registry.named_title(head + index) == Some(tab.title.as_str())
                });
        if same && !self.design_stale {
            return;
        }
        self.design_stale = false;
        self.sync(tabs, Registry::build(self.design, published));
    }

    /// Fills `enabled` from the settings ids the registry knows, or from every registry id with no
    /// settings list, and keeps the selection on the tab it was on. The first registry id stays
    /// enabled whatever the settings name. Under redesign `panel.tabs` is ignored: every tab shows
    /// in registry order.
    fn enable(&mut self, tabs: &[String], selected: usize) {
        let tabs: &[String] = match self.registry.design() {
            PanelDesign::Redesign => &[],
            PanelDesign::Classic => tabs,
        };
        let mut enabled: Vec<usize> = if tabs.is_empty() {
            (0..self.registry.len()).collect()
        } else {
            self.registry.position("home").into_iter().chain(
                tabs.iter().filter_map(|id| self.registry.position(id)))
                .collect()
        };
        // A tab an extension published shows without the user naming it, because the extension
        // loaded it. Naming any extension tab in the settings means the user picked the strip, so
        // only the named tabs appear.
        let head = self.registry.head();
        let names_tail = enabled.iter().any(|index| *index >= head);
        if !names_tail {
            for index in head..self.registry.len() {
                if !enabled.contains(&index) {
                    enabled.push(index);
                }
            }
        }
        for id in &self.reached {
            if let Some(index) = self.registry.position(id)
                && !enabled.contains(&index)
            {
                enabled.push(index);
            }
        }
        if enabled.is_empty() {
            enabled.push(0);
        }
        self.enabled = enabled;
        self.selected = self
            .enabled
            .iter()
            .position(|index| *index == selected)
            .unwrap_or(0);
    }

    pub fn next_tab(&mut self) {
        self.selected = (self.selected + 1) % self.enabled.len();
        self.picked();
    }

    pub fn prev_tab(&mut self) {
        self.selected = (self.selected + self.enabled.len() - 1) % self.enabled.len();
        self.picked();
    }

    /// A tab the user picks ends a pending restore: the tab they chose stays when the extension tab the
    /// restart carried loads.
    fn picked(&mut self) {
        self.restored_tab = None;
    }

    /// Moves to the next of `resolved` HUD tabs, stopping at the last one. A selection left past the
    /// end by a tab that stopped resolving counts from the last tab.
    pub fn next_hud_tab(&mut self, resolved: usize) {
        if resolved > 0 {
            let last = resolved - 1;
            self.hud_selected_tab = (self.hud_selected_tab.min(last) + 1).min(last);
            self.picked();
        }
    }

    /// Moves to the previous of `resolved` HUD tabs, stopping at the first one.
    pub fn prev_hud_tab(&mut self, resolved: usize) {
        if resolved > 0 {
            self.hud_selected_tab = self.hud_selected_tab.min(resolved - 1).saturating_sub(1);
            self.picked();
        }
    }

    /// Steps the tab the panel paints: in strip mode with HUD tabs listed, the HUD's own tab (no
    /// wrap); otherwise the column's tab (wraps). Returns whether the column's tab moved.
    pub fn step_tab(&mut self, forward: bool, hud_ids: &[String]) -> bool {
        if self.mode == PanelMode::Strip && !hud_ids.is_empty() {
            let resolved = self.hud_indices(hud_ids).len();
            if forward {
                self.next_hud_tab(resolved);
            } else {
                self.prev_hud_tab(resolved);
            }
            return false;
        }
        if forward {
            self.next_tab();
        } else {
            self.prev_tab();
        }
        true
    }

    /// The registry indices of the HUD tabs `ids` name, in order. Unknown ids are skipped.
    fn hud_indices(&self, ids: &[String]) -> Vec<usize> {
        ids.iter()
            .filter_map(|id| self.registry.position(id))
            .collect()
    }

    /// The tab the panel paints this frame. In strip mode with HUD tabs listed it is the HUD's own
    /// tab, clamped into range, and `None` when none of them resolve. Otherwise it is the column's
    /// selected tab.
    fn shown(&self, hud_ids: &[String]) -> Option<Shown> {
        if self.mode != PanelMode::Strip || hud_ids.is_empty() {
            return Some(Shown {
                index: self.selected(),
            });
        }
        let hud = self.hud_indices(hud_ids);
        hud.get(self.hud_selected_tab.min(hud.len().saturating_sub(1)))
            .map(|&index| Shown { index })
    }

    /// Gets the currently selected HUD tab index.
    pub fn hud_selected_index(&self) -> usize {
        self.hud_selected_tab
    }

    /// Flips the Lanes tab between the flat list and the tree.
    pub fn toggle_lanes_tree(&mut self) {
        self.lanes_tree = !self.lanes_tree;
    }

    /// Selects the tab at `index` in `enabled`, the order the strip draws them in.
    pub fn select_index(&mut self, index: usize) {
        if index < self.enabled.len() {
            self.selected = index;
            self.picked();
        }
    }

    /// Records that the chat reached `id` outside `panel.tabs`, and enables it when the registry holds
    /// it. A column-only id has no registry tab, so it is only recorded.
    pub fn reach(&mut self, id: &str) {
        if !self.is_reached(id) {
            self.reached.push(id.to_string());
        }
        if let Some(index) = self.registry.position(id)
            && !self.enabled.contains(&index)
        {
            self.enabled.push(index);
        }
    }

    /// Whether the chat reached `id` outside `panel.tabs`.
    pub fn is_reached(&self, id: &str) -> bool {
        self.reached.iter().any(|at| at == id)
    }

    /// The ids the chat reached outside `panel.tabs`, in the order it reached them.
    pub fn reached_ids(&self) -> &[String] {
        &self.reached
    }

    /// Selects the tab with `id`. A registry tab that `panel.tabs` leaves out is reached and kept
    /// enabled for the life of the chat (docs/panel.md).
    pub fn select_id(&mut self, id: &str) {
        let Some(index) = self.registry.position(id) else {
            return;
        };
        match self.enabled.iter().position(|at| *at == index) {
            Some(at) => self.selected = at,
            None => {
                self.enabled.push(index);
                self.reached.push(id.to_string());
                self.selected = self.enabled.len() - 1;
            }
        }
        self.picked();
    }

    /// Selects the enabled tab whose registry id `word` names, ignoring ASCII case. A place is not
    /// an id here. Returns whether a tab matched.
    pub fn select_id_named(&mut self, word: &str) -> bool {
        let at = self.enabled.iter().position(|index| {
            self.registry
                .id(*index)
                .is_some_and(|id| id.eq_ignore_ascii_case(word))
        });
        match at {
            Some(index) => {
                self.selected = index;
                self.picked();
                true
            }
            None => false,
        }
    }

    /// The selected registry index.
    pub fn selected(&self) -> usize {
        self.enabled[self.selected]
    }

    /// The selected tab's id.
    pub fn selected_id(&self) -> &str {
        self.registry.id(self.selected()).unwrap_or_default()
    }

    /// The mode, the column's tab and the HUD's tab, as a refresh snapshot carries them across an exec.
    pub fn snapshot(&self) -> PanelSnapshot {
        PanelSnapshot {
            mode: self.mode.arm().to_owned(),
            tab: self.selected_id().to_owned(),
            hud_tab: self.hud_selected_tab,
            column: None,
            reached: self.reached.clone(),
            dock_cols: self.dock_cols,
        }
    }

    /// Puts the panel back where a snapshot left it. A mode the snapshot does not name keeps the mode the chat
    /// opened in. The mode is assigned, not set through `set_mode`, so the restored panel does not sweep in.
    /// The tabs the chat reached outside `panel.tabs` come back reached. The selected tab is restored only when
    /// it is listed, reached, or not in the registry yet, so a tab `panel.tabs` no longer names does not come back.
    /// A tab the registry does not hold yet is applied by `sync` once it does.
    pub fn restore(&mut self, saved: &PanelSnapshot) {
        if let Some(mode) = PanelMode::from_arm(&saved.mode) {
            self.mode = mode;
        }
        if let Some(cols) = saved.dock_cols {
            self.dock_cols = Some(cols);
            self.cols = cols;
        }
        for id in &saved.reached {
            self.reach(id);
        }
        let known = self.registry.position(&saved.tab);
        let listed = known.is_some_and(|index| self.enabled.contains(&index));
        if listed || known.is_none() || saved.reached.contains(&saved.tab) {
            self.select_id(&saved.tab);
            if self.selected_id() != saved.tab {
                self.restored_tab = Some(saved.tab.clone());
            }
        }
        self.hud_selected_tab = saved.hud_tab;
        *self.restored_label.borrow_mut() = saved.column.clone();
        self.restored_column.set(true);
    }

    /// The column's tab label a restart carried, once; `None` when there is none.
    pub fn take_restored_label(&self) -> Option<String> {
        self.restored_label.take()
    }

    /// Whether a restore still waits for the column to show its tab.
    pub fn restored_column(&self) -> bool {
        self.restored_column.get()
    }

    /// Clears the wait for the column once the tab is pushed into it.
    pub fn take_restored_column(&self) -> bool {
        self.restored_column.replace(false)
    }

    /// Scrolls the tab the panel paints so `row` is its first visible row.
    pub fn jump_row(&mut self, row: usize, hud_ids: &[String]) {
        if let Some(shown) = self.shown(hud_ids) {
            *self.hud_slot(shown.index) = row;
        }
        self.sync_agents_cursor();
    }

    /// The one owner of the HUD Inbox's row: keeps it on the first of the two body rows of one of the
    /// `items` listed, so the painted body, the digit keys and the row keys name the same item.
    pub fn clamp_inbox_row(&mut self, items: usize, hud_ids: &[String]) {
        let item = (self.first_row(hud_ids) / 2).min(items.saturating_sub(1));
        self.jump_row(item * 2, hud_ids);
    }

    /// Moves the painted tab's first visible row by `rows`, never above the top or below the last
    /// row the last paint drew.
    pub fn nudge_row(&mut self, rows: isize, hud_ids: &[String]) {
        let last = self.rows_seen.get().saturating_sub(1);
        if let Some(shown) = self.shown(hud_ids) {
            let row = self.hud_slot(shown.index);
            *row = (*row).saturating_add_signed(rows).min(last);
        }
        self.sync_agents_cursor();
    }

    fn hud_slot(&mut self, index: usize) -> &mut usize {
        &mut self.hud_scroll[index]
    }

    /// The Agents tab's cursor is its scroll row. Every scroll change copies it here, so a key
    /// that lands before the next paint reads the row the last key moved to.
    fn sync_agents_cursor(&mut self) {
        self.views.agents.cursor = self
            .registry
            .position(PanelTab::Agents.id())
            .and_then(|at| self.hud_scroll.get(at).copied())
            .unwrap_or(0);
    }

    /// The first visible row of the tab the panel paints, `0` when none is painted.
    pub fn first_row(&self, hud_ids: &[String]) -> usize {
        self.shown(hud_ids)
            .map_or(0, |shown| self.hud_scroll[shown.index])
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Whether the Agents tab is the native face, whose rows the lane actions act on. True under both
    /// designs: `COLUMN` and `REDESIGN` in frank-panel-tabs both give Agents `ColumnFace::Native`. Kept
    /// because the lane-action and child-click callers still read it.
    pub fn agents_native(&self) -> bool {
        self.registry
            .column()
            .iter()
            .any(|tab| tab.id == PanelTab::Agents.id() && tab.face == ColumnFace::Native)
    }
}

impl Default for Sidebar {
    fn default() -> Self {
        Self::new(
            PanelMode::Closed,
            0,
            DEFAULT_CYCLE.to_vec(),
            FxConfig::off(),
            &[],
            "inbox",
            PanelDesign::Classic,
        )
    }
}

/// The tab the panel paints, as a registry index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shown {
    index: usize,
}

/// The bounds the side panel's column and popup are drawn within, its todo preview length, and the
/// Lanes tab's row cap and tree threshold, from the `panel.*` settings.
#[derive(Debug, Clone)]
pub struct PanelLimits {
    pub cols: u16,
    pub hud_cols: u16,
    pub hud_place: HudPlace,
    /// `panel.issueShape`: where an `/issue` card is drawn.
    pub issue_shape: IssueShape,
    /// `panel.sidechatStrip`: whether the sidechat strip shows the `/issue` drawer's state.
    pub sidechat_strip: bool,
    /// `panel.sidechatGlyph`: the glyph the sidechat strip draws before its label.
    pub sidechat_glyph: String,
    pub hud_float_wrap: bool,
    pub hud_show_empty: bool,
    /// `panel.waitingView`: a running HUD agent's last-event line reads its lane's activity word.
    pub waiting_view: bool,
    /// `panel.hudYieldsToPanel`: whether the HUD is held back while a `frank panel` program is attached, unless a decision is open.
    pub hud_yields_to_panel: bool,
    pub min_cols: u16,
    pub chat_min_cols: u16,
    pub popup_percent: u16,
    /// `panel.readingHeightPercent`: the stacked panel's height in the Inbox reading view.
    pub reading_height_percent: u16,
    /// `panel.readingChatRows`: the rows the chat keeps above that panel.
    pub reading_chat_rows: u16,
    /// `panel.detailPreviewBytes`: the bytes the Selected Detail pane's skill preview keeps.
    pub preview_bytes: usize,
    pub todo_preview_rows: usize,
    /// Rows the Lanes tab shows at most.
    pub lane_rows: usize,
    /// The collapse threshold the Lanes tab's tree view takes.
    pub tree_collapse_threshold: usize,
    pub agent_rows: usize,
    /// `panel.hudTabs`: the minimised panel's tab ids.
    pub hud_tabs: Vec<String>,
}

/// The last finished session listing read: the directory it read, its rows, newest activity
/// first, and whether it failed. A failed read keeps the rows of the one before it.
struct SessionListingsRead {
    dir: PathBuf,
    rows: Arc<Vec<SessionListing>>,
    failed: bool,
}

/// The empty listing a caller shows before the first read for its directory lands.
static EMPTY_SESSIONS: LazyLock<Arc<Vec<SessionListing>>> =
    LazyLock::new(|| Arc::new(Vec::new()));
/// The last finished read, for whichever directory it read.
static SESSIONS_READ: Mutex<Option<SessionListingsRead>> = Mutex::new(None);
/// Set while a session listing read runs, so the two callers start at most one between them.
static SESSIONS_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// When the last session listing read ended, whatever its outcome. A new read waits `sample` after it.
static SESSIONS_ENDED: Mutex<Option<Instant>> = Mutex::new(None);
/// Signalled when the first read for a directory lands, so an idle chat draws it.
static SESSIONS_LANDED: Notify = Notify::const_new();

/// Waits until the first session listing read for a directory lands. A later read of the same
/// directory does not wake it: read, draw, read would spin an idle chat.
pub async fn session_listings_landed() {
    SESSIONS_LANDED.notified().await;
}

/// The last finished session listing read for `dir`, newest activity first, whether a read for
/// that directory has finished, and whether the last one failed: empty and false until the first
/// read lands, and never a list read for another directory. A failed read keeps the rows last read.
/// Starts a read on a named std thread when none runs and `sample` has
/// passed since the last one ended; the read stats and parses every session file, so it never runs
/// on the UI thread. No lock is held while files are read.
pub fn session_listings(
    dir: Option<&Path>,
    sample: Duration,
) -> (Arc<Vec<SessionListing>>, bool, bool) {
    let (rows, loaded, failed) = {
        let held = SESSIONS_READ
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match (dir, held.as_ref()) {
            (Some(dir), Some(read)) if read.dir.as_path() == dir => {
                (Arc::clone(&read.rows), true, read.failed)
            }
            _ => (Arc::clone(&EMPTY_SESSIONS), false, false),
        }
    };
    let Some(dir) = dir else {
        return (rows, loaded, failed);
    };
    let due = {
        let ended = SESSIONS_ENDED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ended.is_none_or(|at| at.elapsed() >= sample)
            && SESSIONS_IN_FLIGHT
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    };
    if due {
        start_session_listings(dir.to_path_buf());
    }
    (rows, loaded, failed)
}

fn start_session_listings(dir: PathBuf) {
    let job = move || read_session_listings(&dir);
    if std::thread::Builder::new()
        .name("panel-session-listings".to_owned())
        .spawn(job)
        .is_err()
    {
        SESSIONS_IN_FLIGHT.store(false, Ordering::Release);
    }
}

struct ClearSessionsInFlight;
impl Drop for ClearSessionsInFlight {
    fn drop(&mut self) {
        let mut ended = SESSIONS_ENDED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *ended = Some(Instant::now());
        SESSIONS_IN_FLIGHT.store(false, Ordering::Release);
    }
}

fn read_session_listings(dir: &Path) {
    let _clear = ClearSessionsInFlight;
    let read = SessionListing::in_dir(dir).map(|mut rows| {
        rows.sort_by_key(|listing| std::cmp::Reverse(listing.activity_ms));
        Arc::new(rows)
    });
    let first = {
        let mut held = SESSIONS_READ
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let last = held.as_ref().filter(|last| last.dir.as_path() == dir);
        let first = last.is_none();
        let failed = read.is_err();
        let rows =
            read.unwrap_or_else(|_| Arc::clone(last.map_or(&*EMPTY_SESSIONS, |last| &last.rows)));
        *held = Some(SessionListingsRead {
            dir: dir.to_path_buf(),
            rows,
            failed,
        });
        first
    };
    if first {
        SESSIONS_LANDED.notify_one();
    }
}

impl ChatState {
    /// The journal snapshots the Detail and Usage tabs draw. A cached snapshot serves until
    /// `refresh` passes, the session changes, or `panel_window_invalidate` drops it (at a turn end, and when `sync_parts` grows the transcript view).
    /// `entries` runs only on a miss, so a cached publish never copies the journal.
    pub fn panel_window(
        &mut self,
        entries: impl FnOnce() -> Vec<SessionEntry>,
        session: Option<String>,
        window_days: u32,
        refresh: std::time::Duration,
    ) -> (UsageSnapshot, DetailSnapshot) {
        if let Some((at, cached, usage, detail)) = &self.window_cache
            && *cached == session
            && at.elapsed() < refresh
        {
            return (usage.clone(), detail.clone());
        }
        let entries = entries();
        let now_ms = frank_types::now_ms();
        let usage = usage::snapshot(&entries, window_days, now_ms);
        let detail = usage::detail(&entries);
        self.window_cache = Some((
            std::time::Instant::now(),
            session,
            usage.clone(),
            detail.clone(),
        ));
        (usage, detail)
    }

    /// Drops the journal snapshots `panel_window` caches, so the next read takes them afresh.
    pub fn panel_window_invalidate(&mut self) {
        self.window_cache = None;
    }

    /// The side panel's session facts: the phase, the turn, the queue depth and, while the
    /// stream runs, the live decode window.
    pub fn panel_session(&self) -> PanelSession {
        PanelSession {
            phase: self.panel_phase(),
            turn: self.turn,
            queued: self.steering.len() + self.follow_up.len(),
            started_at_ms: Some(self.started_at_ms),
            live: self
                .first_content
                .filter(|_| self.busy_since.is_some())
                .map(|first| LiveDecode {
                    chars: self.streamed_chars,
                    elapsed_ms: first.elapsed().as_millis() as u64,
                }),
            retry: self.marks.retry.clone(),
            compaction: self.marks.compaction.clone(),
        }
    }

    /// The steering then follow-up texts the Queue tab shows.
    pub fn panel_queue(&self) -> (&[String], &[String]) {
        (&self.steering, &self.follow_up)
    }

    /// The session listings the Sessions tab shows, newest activity first.
    pub fn panel_sessions(&self) -> &[SessionListing] {
        self.sessions.as_slice()
    }

    /// Starts a session-listing read off the UI thread when none runs and `sample` has passed
    /// since the last one ended, and takes the last finished list for `dir`. The read opens each
    /// session file, so it never runs on the publish tick or on a frame.
    pub fn panel_sessions_refresh(&mut self, dir: Option<&Path>, sample: Duration) {
        let (rows, ..) = session_listings(dir, sample);
        self.sessions = rows;
    }

    /// The last reply that finished normally, copied for the side panel.
    pub fn panel_last_reply(&self) -> Option<ReplyFacts> {
        self.last_reply.as_ref().map(|call| ReplyFacts {
            usage: call.usage.clone(),
            timing: call.timing,
        })
    }

    pub fn panel_last_event_ms(&self) -> Option<u64> {
        self.last_event
    }

    fn panel_phase(&self) -> SessionPhase {
        phase(PhaseInputs {
            active: self.busy_since.is_some(),
            awaiting_approval: self.approval.is_some() || !self.approvals.is_empty(),
            waiting_on_ask: self.ask.is_some() || !self.asks.is_empty(),
            reply_open: self.reply_open,
            queued: !self.steering.is_empty() || !self.follow_up.is_empty(),
            last_end: self.last_end,
        })
    }

    /// The todo list the side panel shows: the latest one a `todo` result reported this session.
    pub fn panel_todos(&self) -> Vec<TodoPhaseView> {
        phase_views(&self.rosters.todos)
    }

    /// Whether the panel paints tab `id`: in the side panel or HUD, or on the redesign Config page.
    pub fn panel_shows(&self, id: &str, hud_ids: &[String]) -> bool {
        let registry = self.sidebar.registry();
        let Some(shown) = self.sidebar.shown(hud_ids).filter(|_| self.sidebar.mode.open()) else { return false; };
        let shown_id = registry.id(shown.index);
        shown_id == Some(id) || (registry.design() == PanelDesign::Redesign && shown_id == Some(PanelTab::Settings.id())
            && [PanelTab::Extensions, PanelTab::Hooks, PanelTab::Providers].iter().any(|tab| tab.id() == id))
    }

    /// The Providers tab's rows while that tab is shown, so no other tab's document carries
    /// them and no credential command runs for a tab nobody looks at.
    pub fn panel_providers(&self, hud_ids: &[String]) -> Option<Vec<ProviderInfo>> {
        self.panel_shows(PanelTab::Providers.id(), hud_ids)
            .then(|| self.providers.rows())
            .flatten()
    }

    /// Takes the shown tab's own keys, the HUD's tab in strip mode and the column's tab otherwise.
    /// `true` when the tab consumed the key, so a key it does not take still types. The Providers
    /// tab takes one: its refresh key.
    pub fn panel_tab_key(&mut self, id: Option<&str>, hud_ids: &[String]) -> bool {
        if !self.panel_shows(PanelTab::Providers.id(), hud_ids) {
            return false;
        }
        if providers::keys::tab_key(id) != Some(providers::keys::TabKey::Refresh) {
            return false;
        }
        self.providers.refresh();
        true
    }

    /// The side panel as the painter draws it this frame: the mode, tab and column, and the selected
    /// tab's rows from `document`. The painter clamps the column width. The caller passes the
    /// Agents-tab strip text, read from the sidebar, and it shows only in strip mode. `theme_path`
    /// is the theme file the loaded look came from, for the Theme tab's path line, and `theme_name`
    /// the loaded theme's name, for its header. `body_height` takes the view once it is built, may set
    /// its chat rows (the stacked dock's height reads them), and returns the tab body's height in rows.
    pub fn sidebar_view(
        &mut self,
        document: &PanelState,
        look: &Look,
        limits: PanelLimits,
        strip_text: Option<String>,
        screen: ratatui::layout::Rect,
        footer: bool,
        text_width: u16,
        theme_path: Option<&Path>,
        theme_name: Option<&str>,
        body_height: impl FnOnce(&mut PanelView) -> u16,
    ) -> PanelView {
        let panel = &look.panel;
        let strip = self.sidebar.mode == PanelMode::Strip;
        let registry = self.sidebar.registry();
        let tokens = look_map::panel_token_format(&look.footer);
        // The HUD draws only in strip mode. Its tabs are the ones the registry knows; the HUD shows
        // the one at `hud_selected`, clamped into range.
        let hud: Vec<(&str, usize)> = if strip {
            limits
                .hud_tabs
                .iter()
                .filter_map(|id| registry.position(id).map(|index| (id.as_str(), index)))
                .collect()
        } else {
            Vec::new()
        };
        let hud_selected = self
            .sidebar
            .hud_selected_index()
            .min(hud.len().saturating_sub(1));
        let hud_strip_text = if strip { strip_text } else { None };
        let shown = self.sidebar.shown(&limits.hud_tabs);
        let shown_id = shown
            .and_then(|shown| registry.id(shown.index))
            .unwrap_or_default();
        let rules = self
            .drawn_entries()
            .iter()
            .find_map(|entry| match entry {
                Entry::Tool(ToolCard {
                    body: CardBody::Rules(rows),
                    ..
                }) => Some(rows.as_slice()),
                _ => None,
            })
            .unwrap_or_default();
        self.sidebar.see_inbox(
            shown_id == "inbox" && !strip,
            document.inbox.as_ref(),
            document.mail.as_ref(),
        );
        // The panel's rect depends on the view's mode and column, not on its rows, so the view is
        // built first with its rows to come and the body width is read from it.
        let mut view = PanelView {
            mode: self.sidebar.mode,
            tab: self.sidebar.selected,
            cols: self.sidebar.cols,
            wide: self.sidebar.wide,
            hud_cols: self.sidebar.hud_cols.map_or(limits.hud_cols, |cols| {
                u16::try_from(cols).unwrap_or(u16::MAX)
            }),
            hud_place: self.sidebar.hud_place.unwrap_or(limits.hud_place),
            hud_float_wrap: limits.hud_float_wrap,
            hud_show_empty: limits.hud_show_empty,
            hud_yields: limits.hud_yields_to_panel && document.panel_clients > 0,
            min_cols: limits.min_cols,
            chat_min_cols: limits.chat_min_cols,
            popup_percent: limits.popup_percent,
            // The host sets this after the build, from the sidebar's open view.
            reading_view: false,
            reading_height_percent: limits.reading_height_percent,
            reading_chat_rows: limits.reading_chat_rows,
            chat_rows: 0,
            titles: self
                .sidebar
                .enabled
                .iter()
                .map(|index| registry.title(*index, panel).unwrap_or_default())
                .collect(),
            rows: Vec::new(),
            open_rows: Vec::new(),
            where_runs: false,
            scroll: 0,
            hud_progress_strip: hud_strip_text.is_some(),
            hud_strip_text,
            hud_tabs: hud.iter().map(|(id, _)| id.to_string()).collect(),
            hud_selected_tab: hud_selected,
            hud_tab_titles: hud
                .iter()
                .map(|(_, index)| registry.title(*index, panel).unwrap_or_default())
                .collect(),
            hud_summary: if hud.len() > 1 {
                hud.get(hud_selected)
                    .and_then(|(id, _)| hud_summary(id, document))
            } else {
                None
            },
            // Only the strip HUD reads the view's inbox.
            inbox: document.inbox.as_ref().filter(|_| strip).map(hud_inbox),
            mail: document.mail.as_ref().map(hud_mail),
            hud_agents: hud_agents(document, &hud, hud_selected, limits.waiting_view),
        };
        let height = body_height(&mut view);
        // The width the panel body is laid out in, from the function that also clips the rows it draws.
        let width = frank_tui_chat::chat::panel::body_width(screen, &view, footer, text_width);
        let source = TabSource {
            document,
            texts: &self.texts,
            look: panel,
            footer: &look.footer,
            tokens,
            tab: shown_id,
            top: self.sidebar.first_row(&limits.hud_tabs),
            preview_bytes: limits.preview_bytes,
            preview_rows: limits.todo_preview_rows,
            rules,
            lanes: LaneView {
                tree: self.sidebar.lanes_tree,
                rows: limits.lane_rows,
                collapse: limits.tree_collapse_threshold,
            },
            agent_rows: limits.agent_rows,
            views: &self.sidebar.views,
            width,
            height,
            chat: look,
            theme_path,
            theme_name,
            config_rules: document.rules.as_deref().unwrap_or(&[]),
        };
        let has_todo_items = document
            .todos
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|phase| !phase.items.is_empty());
        let hidden_todos = strip && shown_id == PanelTab::Todos.id() && !has_todo_items;
        // A tab with nothing to show still returns a placeholder line, which the HUD would draw as a card.
        let hidden_hud = !limits.hud_show_empty
            && !hud.is_empty()
            && !hud.iter().any(|(id, _)| {
                hud_tab_has_content(id, document, !rules.is_empty(), has_todo_items)
            });
        let rows = match shown {
            Some(shown) if !hidden_todos && !hidden_hud => {
                registry.rows(shown.index, &source).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        self.sidebar.rows_seen.set(rows.len());
        let inbox_shown = shown_id == PanelTab::Inbox.id();
        // Only an Agents-tab agent row opens its lane. The where-it-runs line, the role headings, the detail and
        // state lines get no Open, so `row_target` decides it for each painted line.
        // Only the native surface paints `open_rows` (tsp_parts), so the closed surface builds none.
        // Fleet keeps the id `agents` but paints its own rows, so the classic tree's metadata applies only to the
        // native face.
        let classic_agents = shown_id == PanelTab::Agents.id() && self.sidebar.agents_native();
        let open_rows = if frank_tui::tsp::surface_open() && classic_agents {
            (0..rows.len())
                .map(|index| {
                    matches!(
                        row_target(
                            document,
                            &self.sidebar.views.agents,
                            limits.agent_rows,
                            index
                        ),
                        Some(Selected::Agent(_))
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let where_runs = classic_agents && has_where_runs(document);
        // The list may have shrunk since the row was stored. Two body rows per item; the empty text is one.
        if inbox_shown {
            self.sidebar
                .clamp_inbox_row(rows.len() / 2, &limits.hud_tabs);
        }
        let scroll = self
            .sidebar
            .first_row(&limits.hud_tabs)
            .min(rows.len().saturating_sub(1));
        view.rows = rows;
        view.open_rows = open_rows;
        view.where_runs = where_runs;
        view.scroll = scroll;
        view
    }

    /// The subagent rows the side panel shows: the latest `task` result's children.
    pub fn panel_subagents(&self) -> &[ChildResult] {
        &self.rosters.subagents
    }
}

/// The running agents the HUD lists under its inbox. Only when the HUD names the Agents tab and the
/// selected HUD tab is not Agents, which already lists them.
fn hud_agents(
    document: &PanelState,
    hud: &[(&str, usize)],
    selected: usize,
    waiting_view: bool,
) -> Vec<HudAgent> {
    let names_agents = hud.iter().any(|(id, _)| *id == PanelTab::Agents.id());
    let selected_is_agents = hud
        .get(selected)
        .is_some_and(|(id, _)| *id == PanelTab::Agents.id());
    if !names_agents || selected_is_agents {
        return Vec::new();
    }
    document
        .agents
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|agent| agent.state == SubagentState::Running)
        .map(|agent| HudAgent {
            name: agent_name(agent),
            elapsed: duration_or_dash(agent),
            live: agent
                .activity
                .as_ref()
                .filter(|_| waiting_view)
                .map_or_else(
                    || agent.last_event.clone(),
                    |activity| Some(activity.word(wait_reason(document, agent)).to_owned()),
                ),
        })
        .collect()
}

/// Whether a HUD tab has something to show: an open inbox item (answerable or a report; settled ones
/// are not in `items`), an agent, a fired rule or a todo. Any other tab counts as having content.
fn hud_tab_has_content(id: &str, document: &PanelState, has_rules: bool, has_todos: bool) -> bool {
    if id == PanelTab::Inbox.id() {
        document
            .inbox
            .as_ref()
            .is_some_and(|inbox| !inbox.items.is_empty())
    } else if id == PanelTab::Agents.id() {
        document
            .agents
            .as_ref()
            .is_some_and(|agents| !agents.is_empty())
    } else if id == PanelTab::Rules.id() {
        has_rules
    } else if id == PanelTab::Todos.id() {
        has_todos
    } else {
        true
    }
}

/// The one-line summary a HUD tab shows above its rows, read from the document only. Tabs whose
/// rows come from a disk or service read return `None`.
fn hud_summary(id: &str, document: &PanelState) -> Option<String> {
    Some(match id {
        "todos" => {
            let items: Vec<_> = document
                .todos
                .as_deref()
                .unwrap_or_default()
                .iter()
                .flat_map(|phase| phase.items.iter())
                .collect();
            let done = items
                .iter()
                .filter(|item| item.status == TodoItemStatus::Completed)
                .count();
            format!("{done} of {} done", items.len())
        }
        "agents" => {
            let agents = document.agents.as_deref().unwrap_or_default();
            let running = agents
                .iter()
                .filter(|agent| agent.state == SubagentState::Running)
                .count();
            format!("{running} of {} running", agents.len())
        }
        "lanes" => {
            let lanes = document.lanes.as_deref().unwrap_or_default();
            let running = lanes
                .iter()
                .filter(|lane| lane.state == LaneState::Running)
                .count();
            format!("{running} of {} running", lanes.len())
        }
        "queue" => format!(
            "{} queued",
            document.queue.as_deref().unwrap_or_default().len()
        ),
        "hooks" => format!(
            "{} hooks",
            document.hooks.as_deref().unwrap_or_default().len()
        ),
        "extensions" => format!(
            "{} loaded",
            document
                .extensions
                .as_ref()
                .map_or(0, |view| view.loaded.len())
        ),
        "devices" => {
            let devices = document.devices.as_deref().unwrap_or_default();
            let reachable = devices.iter().filter(|device| device.reachable).count();
            format!("{reachable} of {} reachable", devices.len())
        }
        "sessions" => format!(
            "{} shown",
            document.sessions.as_deref().unwrap_or_default().len()
        ),
        "usage" => super::panel_usage::summary(document)?,
        "settings" => {
            let settings = document.settings.as_deref()?;
            let changed = settings
                .iter()
                .filter(|setting| setting.value != setting.default)
                .count();
            format!("{changed} of {} changed", settings.len())
        }
        "providers" => {
            let providers = document.providers.as_deref()?;
            let all: BTreeSet<&str> = providers.iter().map(|row| row.provider.as_str()).collect();
            let keyed: BTreeSet<&str> = providers
                .iter()
                .filter(|row| {
                    matches!(
                        row.credential,
                        CredentialInfo::Command | CredentialInfo::Env | CredentialInfo::Login
                    )
                })
                .map(|row| row.provider.as_str())
                .collect();
            format!("{} of {} with a key", keyed.len(), all.len())
        }
        "models" => document.model.id.clone(),
        _ => return None,
    })
}

