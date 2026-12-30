//! The top bar's session tabs. A tab press or a tab key switches the chat to that session by the switch
//! every session change runs (`start_switch`), once the reply or hold it arrives in has returned.

use crate::remote::RemoteChat as Chat;
use ratatui::layout::Position;

use super::{Flow, Ui};

impl Ui<'_> {
    /// Switches to the session of the `index`th tab the last frame drew. A no-op when `index` is out
    /// of range or the tab is the current session.
    pub(crate) fn tab_select(&mut self, chat: &Chat, index: usize) {
        let Some(session) = self
            .tab_places
            .get(index)
            .map(|(_, session)| session.clone())
        else {
            return;
        };
        if self.switching.is_some()
            || chat.session_id().as_deref() == Some(session.as_str())
            || self.refuse_switch(chat)
        {
            return;
        }
        self.queue_choice(Flow::HomeAttach(session), None);
    }

    /// Moves `delta` tabs from the current session's tab, wrapping at both ends. With no tab for the
    /// current session, a forward step takes the first tab and a backward step the last.
    pub(crate) fn tab_step(&mut self, chat: &Chat, delta: isize) {
        let len = self.tab_places.len();
        if len == 0 {
            return;
        }
        let current = chat.session_id();
        let from = self
            .tab_places
            .iter()
            .position(|(_, session)| current.as_deref() == Some(session.as_str()))
            .map_or(if delta < 0 { len as isize } else { -1 }, |at| at as isize);
        let index = (from + delta).rem_euclid(len as isize) as usize;
        self.tab_select(chat, index);
    }

    /// The index of the tab a pointer cell lies in, if the last frame drew a tab there.
    pub(super) fn tab_under(&self, column: u16, row: u16) -> Option<usize> {
        self.tab_places
            .iter()
            .position(|(rect, _)| rect.contains(Position::new(column, row)))
    }
}
