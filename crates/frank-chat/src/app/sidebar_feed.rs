//! v2's data into old Frank's sidebar (`sidebar`). Each submodule reads what it needs
//! from the chat (`Ui`, `Chat`), converts it into the type an old Frank reader already takes and
//! calls that reader's own publish or set entry point. `publish_panel` runs them under its due gate,
//! except the theme and the providers, which `feed_paint` publishes on every paint. Config reaches
//! the column through `sidebar` setters.

use frank_tui_chat::chat::panel::PanelMode;

use crate::tab_mode::lane_view;

pub(crate) mod agents;
pub(crate) mod asks;
pub(crate) mod devices;
pub(crate) mod extensions;
pub mod gates;
pub(crate) mod hooks;
pub(crate) mod inbox;
pub(crate) mod irc;
pub(crate) mod models;
mod providers;
pub(crate) mod home;
mod queue;
pub(crate) mod sessions;
pub(crate) mod settings;
pub(crate) mod strip;
pub mod theme;
pub(crate) mod todos;
pub(crate) mod units;
pub(crate) mod usage;

/// Whether the column draws a tab's rows under its strip: docked or popup, the modes `render.rs` draws the
/// column in. The tab's name does not decide it: an extension tab has no static name (`frank_sidebar::active_tab`
/// is empty for it), and the column still draws it.
fn column_draws_tab(mode: PanelMode) -> bool {
    super::panel::paints_rows(mode)
}

impl super::Ui<'_> {
    /// The two publishes that read memory only and must match the chat's look and state on the
    /// same frame, so they run on every paint and not on the panel's due gate.
    pub(super) fn feed_paint(&self) {
        theme::publish(self);
        providers::publish(self);
    }

    /// Returns true when an Agents Frank unit row first appeared on this publish.
    ///
    /// A tab's publisher runs only while the docked or popup column draws that tab, the same test
    /// `panel.rs` makes for Sessions: `active_tab` is the tab the column paints. A hidden tab is not
    /// published; it is published at the first publish after it is shown. The strip has no tab of its
    /// own and always runs. The Agents rows are the exception: the pipeline row every column tab draws
    /// under the strip reads them, so they publish while any column tab is drawn, and the new-row effect
    /// fires only on the Agents tab.
    pub(super) fn feed_sidebar(&mut self, chat: &super::Chat) -> bool {
        let tab = if super::panel::paints_rows(self.state.sidebar.mode) {
            frank_sidebar::active_tab()
        } else {
            String::new()
        };
        let drawn = |name: &str| tab.eq_ignore_ascii_case(name);
        // The chat asks the daemon for the process list only while its column draws Devices: the Devices TOP row
        // reads it, and the daemon walks the table only while a subscriber asked.
        // It asks for the reply text on screen only: the tree draws the last rows of every lane's, so the terminal's
        // width sets how much of each it needs, and a lane view draws its tiles' whole texts.
        let columns = if drawn("Agents") || drawn("Home") {
            self.terminal.size().map_or(0, |size| size.width)
        } else {
            0
        };
        lane_view::set_tree_drawn(columns);
        let lanes = lane_view::feed_lanes().borrow().clone();
        chat.set_feed_wants(drawn("Devices"), lanes.viewed, lanes.reply_chars);
        // The Agents progress strip (the Strip-mode HUD line) is a reader of the Agents progress
        // state, not the Agents tab, so it runs when progress is wanted even while the Agents tab
        // is not drawn (`progress_wanted` is its own test).
        let appeared =
            column_draws_tab(self.state.sidebar.mode) && agents::publish(self, chat.panel_settings().waiting_view) && drawn("Agents");
        if !drawn("Agents") && frank_sidebar::progress_wanted() {
            agents::publish_progress(self);
        }
        if drawn("Hooks") {
            hooks::publish(self);
        }
        if drawn("Gates") {
            gates::publish(self);
        }
        if drawn("Queue") {
            queue::publish(self);
        }
        strip::publish(self);
        // The strip order is set now, so a restored tab's index is right.
        if self.state.sidebar.take_restored_column() {
            strip::show_restored(&self.state.sidebar);
        }
        if drawn("Extensions") {
            extensions::publish(self);
        }
        if drawn("Sessions") {
            sessions::publish(self);
        }
        if self.recent_column_draws() {
            sessions::publish_recent(self);
        }
        if drawn("Models") {
            models::publish(self);
        }
        if drawn("Settings") {
            settings::publish(self, &chat.panel_settings().settings_rows);
        }
        if drawn("IRC") {
            irc::publish(self, chat);
        }
        // `inbox` is the Work tab's id under the redesign, and its TODOS section reads these rows.
        if drawn("Todos") || drawn("Inbox") {
            todos::publish(self);
            asks::publish(self);
        }
        // The pipeline row every column tab draws counts the board's unit stages from what this publishes, so the
        // units publish while any column tab is drawn, not only on the Units tab.
        if column_draws_tab(self.state.sidebar.mode) {
            units::publish(self);
        }
        // Runs in every panel mode, so the Inbox rows and the strip's open count stay current. The
        // call marks the rows read once the Inbox tab has stopped drawing them.
        inbox::publish(self, drawn("Inbox"));
        if drawn("Usage") {
            usage::publish(self);
        }
        appeared
    }

    /// Whether the redesign's session column draws this frame: the test `render.rs` paints it
    /// with (`sidebar_area` gives it a rect). Independent of the side panel's Sessions tab.
    fn recent_column_draws(&self) -> bool {
        let Ok(size) = self.terminal.size() else {
            return false;
        };
        let area = ratatui::layout::Rect::new(0, 0, size.width, size.height);
        let footer = !self.look.footer.segments.is_empty();
        // The render's view has the sidebar's own mode, so it exists with a Docked mode exactly
        // when a document is held and the sidebar is docked.
        if self.document.is_some() && self.state.sidebar.mode == PanelMode::Docked {
            return false;
        }
        frank_tui_chat::chat::sidebar::sidebar_area(area, None, footer, &self.look).is_some()
    }

    /// Makes the side panel's selection one: the column owns it while the column paints, v2's own
    /// panel while the HUD does. Runs before the document is built, so the section the selected tab
    /// reads is the one on screen.
    pub(super) fn sync_sidebar_selection(&mut self) {
        strip::sync_selection(self);
    }

    /// Pushes v2's selected tab into the column. `/panel <id>` calls it after it selects, so the
    /// column and v2 agree before `sync_sidebar_selection` reads the column back.
    pub(super) fn show_sidebar_selection(&self) {
        strip::show_selected(&self.state.sidebar);
    }

    /// `/panel <name or place>` for a column tab: selects the painted strip's tab and shows it in the
    /// column. Returns whether a tab matched.
    pub(super) fn show_painted_tab(&mut self, word: &str) -> bool {
        strip::show_painted(self, word)
    }
}

