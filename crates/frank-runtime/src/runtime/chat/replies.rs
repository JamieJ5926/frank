//! The root chat's message entries read from one point on, for the Inbox's Replies folder.

use super::*;
use frank_session::session::entries::SessionMessageEntry;
use frank_session::session::store::Role;

impl Chat {
    /// The message entries after `after` in file order, or every one when `after` is `None`. Each
    /// keeps its entry id; an assistant reply's timestamp is on its message.
    pub fn message_entries_after(&self, after: Option<&str>) -> Result<Vec<SessionMessageEntry>> {
        let session = self.session.borrow();
        let entries = session.entries_after(after, |kind| matches!(kind, Kind::Message(_)))?;
        Ok(entries
            .into_iter()
            .filter_map(|entry| match entry.into_owned() {
                SessionEntry::Message(message) => Some(message),
                _ => None,
            })
            .collect())
    }

    /// The message entries newest first until `visit` returns false; see
    /// `SessionManager::visit_messages_newest_first`.
    pub fn visit_messages_newest_first(
        &self,
        visit: impl FnMut(&str, Role, bool, &mut dyn FnMut() -> Result<SessionMessageEntry>) -> Result<bool>,
    ) -> Result<()> {
        self.session.borrow().visit_messages_newest_first(visit)
    }
}
