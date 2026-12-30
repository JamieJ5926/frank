//! The session column's Usage section data: this session's input and output token totals and its
//! cache hit rate, summed with `session_usage` over the session's journal entries.

use frank_tui_chat::chat::sidebar::SidebarSection;

use super::super::panel_usage::cache_percent;
use super::super::{ChatState, SessionEntry, session_usage};

impl ChatState {
    /// The session column's Usage section: `None` when the chat has no session id. `entries` is the
    /// session's journal entries (`chat.tree()`), summed with `session_usage`: a token count no row
    /// reports reads zero, and the cache hit rate is `None` when the prompt total is zero.
    pub fn sidebar_usage(&self, entries: &[SessionEntry]) -> Option<SidebarSection<'static>> {
        if self.sidebar_session_id.is_empty() {
            return None;
        }
        let totals = session_usage(entries).totals;
        let input = totals.input.unwrap_or(0);
        let output = totals.output.unwrap_or(0);
        Some(SidebarSection::Usage {
            input,
            output,
            cache_hit_pct: cache_percent(
                input,
                totals.cache_read.unwrap_or(0),
                totals.cache_write.unwrap_or(0),
            ),
        })
    }
}
