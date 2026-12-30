//! The root chat's message entries read from one point on, for the Inbox's Replies folder.

use super::*;
use frank_session::session::entries::SessionMessageEntry;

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
}
