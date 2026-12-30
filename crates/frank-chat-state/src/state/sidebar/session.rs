//! The redesign session column's Session section: the project folder's basename and one line of the
//! short session id, the mode (`plan` or `build`) and the profile, below the session's title.

use std::path::Path;

use frank_tui_chat::chat::sidebar::SidebarSection;

use crate::state::ChatState;

impl ChatState {
    /// Rebuilds `sidebar_id_line` as `id <first 6 chars of sidebar_session_id> · <mode> · profile
    /// <profile>`, leaving out the id part when the session id is empty and the profile part when
    /// there is none. `refresh_home` calls `set_sidebar_session_id` every frame before the column
    /// draws, so the line also picks up `set_project`, `set_plan` and `set_profile` changes.
    pub(super) fn refresh_sidebar_line(&mut self) {
        self.sidebar_id_line.clear();
        if !self.sidebar_session_id.is_empty() {
            self.sidebar_id_line.push_str("id ");
            self.sidebar_id_line
                .extend(self.sidebar_session_id.chars().take(6));
            self.sidebar_id_line.push_str(" · ");
        }
        self.sidebar_id_line
            .push_str(if self.plan { "plan" } else { "build" });
        if let Some(profile) = self.profile.as_deref().filter(|name| !name.is_empty()) {
            self.sidebar_id_line.push_str(" · profile ");
            self.sidebar_id_line.push_str(profile);
        }
    }

    /// The Session section's rows, in order: the project folder's basename (from `set_project`)
    /// when the project has one, then the id line `refresh_sidebar_line` built. `Title` is the
    /// column's only section variant, so each row is one `Title`.
    pub(super) fn session_section(&self) -> Vec<SidebarSection<'_>> {
        let project = Path::new(&self.project)
            .file_name()
            .and_then(|name| name.to_str());
        let mut rows = Vec::with_capacity(2);
        if let Some(project) = project {
            rows.push(SidebarSection::Title(project));
        }
        rows.push(SidebarSection::Title(self.sidebar_id_line.as_str()));
        rows
    }
}
