//! The session column's Jump section: the chat's user messages, most recent first, as the entry
//! index and first line the column lists. Selecting a row scrolls the transcript to that entry.

use frank_tui_chat::chat::model::JumpRow;
use frank_tui_chat::chat::sidebar::{jump_hit, jump_layout, sidebar_area};
use ratatui::crossterm::event::MouseEvent;
use ratatui::layout::Rect;

use super::*;

/// The Jump section's rows for `entries`: every `Entry::User`, most recent first, with its index
/// in `entries` and its first line. A message with no text still lists, with an empty preview.
pub fn jump_rows(entries: &[Entry]) -> Vec<JumpRow> {
    entries
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(entry, row)| match row {
            Entry::User { text, .. } => Some(JumpRow {
                entry,
                preview: text.lines().next().unwrap_or_default().to_owned(),
            }),
            _ => None,
        })
        .collect()
}

impl ChatState {
    /// Picks `entry` from the session column's Jump section and scrolls the transcript to it.
    pub fn select_jump(&mut self, entry: usize) {
        self.jump_selected = Some(entry);
        self.scroll_to_entry(entry);
    }

    /// Records the transcript row tops the chat's own window laid its entries out at.
    pub fn set_jump_tops(&mut self, tops: Vec<usize>) {
        self.jump_tops = tops;
    }

    /// Scrolls the transcript to the top row of the entry at `entry`, as the session column's
    /// Jump section names it. Leaves the view where it is when no window has laid that entry out.
    pub fn scroll_to_entry(&mut self, entry: usize) {
        if let Some(top) = self.jump_tops.get(entry).copied() {
            self.scroll.set_offset(top);
        }
    }

    /// A left press on the session column's Jump section at `mouse`: scrolls the transcript to the
    /// Jump row under the pointer when `sidebar_area` gives the column one over `area` for `view`,
    /// `footer` and `look`, with `workspace` the Workspace section the column paints. Says whether
    /// the press landed on a Jump row.
    pub fn jump_press(
        &mut self,
        area: Rect,
        view: Option<&PanelView>,
        footer: bool,
        look: &Look,
        workspace: Option<&WorkspaceData>,
        mouse: &MouseEvent,
    ) -> bool {
        let Some(rect) = sidebar_area(area, view, footer, look) else {
            return false;
        };
        let hit = {
            let sections = self.sidebar_sections(&[], workspace);
            jump_hit(rect, &jump_layout(rect, &sections), mouse.column, mouse.row)
        };
        let Some(entry) = hit else {
            return false;
        };
        self.select_jump(entry);
        true
    }

    /// Forgets the Jump row picked by a click, so only the Enter right after that click jumps.
    pub fn jump_clear(&mut self) {
        self.jump_selected = None;
    }

    /// Enter on the focused session column: scrolls the transcript to the Jump row last picked
    /// there, while `redesign` is on, the column is not docked and that entry is still a user
    /// message of this chat's transcript. Says whether it scrolled.
    pub fn jump_enter(&mut self, redesign: bool) -> bool {
        if !redesign || self.sidebar.mode == PanelMode::Docked {
            return false;
        }
        let Some(entry) = self.jump_selected else {
            return false;
        };
        if !jump_rows(self.drawn_entries()).iter().any(|row| row.entry == entry) {
            return false;
        }
        self.scroll_to_entry(entry);
        true
    }
}
