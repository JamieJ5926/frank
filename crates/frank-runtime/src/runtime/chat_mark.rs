use super::*;

impl Chat {
    /// The entry id of the newest branch message from the user, `None` when the branch holds
    /// none or cannot be read: the same empty answer `leaf_id` gives a session with no leaf,
    /// held here so a caller never has to guess whether a missing mark means "changed".
    /// The session picks the entry, so only the answer crosses the borrow.
    pub fn last_user_entry_id(&self) -> Option<String> {
        self.session.borrow().last_user_entry_id()
    }
}

/// Whether a call finished normally on a reply. The footer shows the stats of such a call only.
pub fn completed_reply(call: &Call) -> bool {
    matches!(call.outcome, Outcome::Ok)
        && matches!(
            call.stop_reason,
            Some(
                StopReason::Stop
                    | StopReason::Pause
                    | StopReason::Length
                    | StopReason::ToolUse
            )
        )
}
