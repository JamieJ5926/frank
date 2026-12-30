//! The keys the Providers tab answers to. The chat reads a key and asks the selected tab what it
//! means, so the tab owns the list and the chat owns the bindings.

/// What a key does in the Providers tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabKey {
    /// Reads the credential sources again now, instead of waiting for `panel.providersProbeSecs`.
    Refresh,
}

/// The chat action id that reads the tab's credential sources again. The keybindings table names
/// it, and `frank_modes::chat::keymap::Action::PanelRefresh` reports it.
pub const REFRESH_ACTION: &str = "app.chat.panelRefresh";

/// What the Providers tab makes of the chat action `id`, or `None` when the tab does not take it.
pub fn tab_key(id: Option<&str>) -> Option<TabKey> {
    (id == Some(REFRESH_ACTION)).then_some(TabKey::Refresh)
}
