//! The redesign's session column sections: the rows the chat draws in the session column right of
//! the transcript (`frank_tui_chat::chat::sidebar`, which draws it at wide widths from
//! `chat.sidebarMinCols` and `chat.sidebarCols`). This is NOT the side panel (`frank-sidebar`,
//! this crate's `state/panel.rs`): the side panel docks or pops up under either design.

mod context;
mod recent;
mod usage;
mod session;
mod workspace;
mod jump;
use workspace::WorkspaceData;

use super::*;
use super::SessionEntry;
use frank_tui_chat::chat::sidebar::SidebarSection;
pub use recent::{RECENT_CAP, RecentInput, RecentSession};

impl ChatState {
    /// The workspace section's data: the working directory, its branch and how many files the
    /// working tree has changed. `WorkspaceData`'s module is not public to other crates, so the chat
    /// builds it through here.
    pub fn workspace_data(cwd: String, branch: String, changed: usize) -> WorkspaceData {
        WorkspaceData {
            cwd,
            branch,
            changed,
        }
    }
}

// The lifetime is on the impl block because the returned sections borrow both the session's title
// from `self` and the workspace fields from `workspace`.
impl<'a> ChatState {
    /// The section list the session column draws, top to bottom: the session's title when the
    /// session has a name (the one `set_session` keeps from the daemon's session record), then the
    /// Session section (`session::session_section`), the workspace section when `workspace` is
    /// given, the Context meter when the last reply's total and the window are known, the Usage
    /// section when the session has an id, its Jump section, one row per user message, most recent
    /// first, and last the RECENT section when `recent` has rows.
    pub fn sidebar_sections(
        &'a self,
        entries: &[SessionEntry],
        workspace: Option<&'a WorkspaceData>,
    ) -> Vec<SidebarSection<'a>> {
        let mut sections = self
            .session
            .as_deref()
            .map_or_else(Vec::new, |name| vec![SidebarSection::Title(name)]);
        sections.extend(self.session_section());
        if let Some(workspace) = workspace {
            sections.push(SidebarSection::Workspace {
                heading: "WORKSPACE",
                cwd: workspace.cwd.as_str(),
                branch: workspace.branch.as_str(),
                changed: workspace.changed,
            });
        }
        if let Some(context) = self.context_section() {
            sections.push(context);
        }
        if let Some(usage) = self.sidebar_usage(entries) {
            sections.push(usage);
        }
        sections.push(SidebarSection::Jump {
            rows: jump::jump_rows(self.drawn_entries()),
            selected: self.jump_selected,
        });
        if !self.recent.is_empty() {
            sections.push(SidebarSection::Sessions {
                heading: "RECENT",
                rows: self
                    .recent
                    .iter()
                    .map(|row| (row.title.as_str(), row.age.as_str(), row.is_current))
                    .collect(),
            });
        }
        sections
    }

    /// Sets the session id the session column's Session section draws; `None` clears it. Either
    /// way `refresh_sidebar_line` rebuilds the section's id line from the id, mode and profile.
    pub fn set_sidebar_session_id(&mut self, id: Option<String>) {
        self.sidebar_session_id = id.unwrap_or_default();
        self.refresh_sidebar_line();
    }
}
