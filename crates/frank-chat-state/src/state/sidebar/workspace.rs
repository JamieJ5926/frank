//! The workspace the session column's Workspace section shows
//! (`frank_tui_chat::chat::sidebar::SidebarSection::Workspace`): the directory the chat runs in,
//! its branch and how many files the working tree has changed.

/// The workspace the chat runs in, for the session column: the working directory, its branch and
/// how many files the working tree has changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceData {
    pub cwd: String,
    pub branch: String,
    pub changed: usize,
}
