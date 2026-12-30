//! The pieces of the chat's redial that the connection, the attach and the commands share: the
//! refusal a command gets while the link is down, and the builder access to a fresh chat.

use super::ChatInner;

/// The refusal a command gets while the link is not up. The loop redials in the background, so the
/// command returns at once and the user sends again once the link reads up.
pub(super) const DAEMON_DOWN: &str =
    "the daemon is down, reconnecting; the chat redials in the background";

impl ChatInner {
    /// Marks an inline attach that takes the chat: a background redial still running stops, rather
    /// than adopting the session it started with over this one.
    pub(crate) fn take_over(&self) {
        self.takeovers.set(self.takeovers.get() + 1);
    }
}

/// The chat a builder sets a field on: a connect returns it with one owner, before any task holds it.
pub(super) fn fresh(chat: &mut super::RemoteChat) -> &mut ChatInner {
    std::rc::Rc::get_mut(chat).expect("a chat is built before a redial task holds it")
}
