//! The sidebar's Recent section: this session first, then the newest other sessions, each with
//! its age. The rows are owned Strings so the borrowed sections `sidebar_sections` returns can
//! point into `ChatState.recent` without leaking.

use crate::state::ChatState;

/// How many sessions the Recent section lists, this session included.
pub const RECENT_CAP: usize = 5;

/// One row of the Recent section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentSession {
    pub id: String,
    pub title: String,
    pub age: String,
    pub is_current: bool,
}

/// One session handed to `fill_recent`: the listing fields Recent needs plus the age already
/// formatted by frank-chat, so this module does not depend on frank-chat.
#[derive(Debug, Clone)]
pub struct RecentInput {
    pub id: String,
    pub title: String,
    pub age: String,
}

impl ChatState {
    /// Replaces `recent` with this session first (if `current` is among `sessions`) and then the
    /// other sessions in the order given, up to `RECENT_CAP` rows in total.
    pub fn fill_recent(&mut self, sessions: Vec<RecentInput>, current: Option<&str>) {
        let mut rows: Vec<RecentSession> = Vec::with_capacity(RECENT_CAP);
        if let Some(id) = current {
            if let Some(hit) = sessions.iter().find(|s| s.id == id) {
                rows.push(RecentSession {
                    id: hit.id.clone(),
                    title: hit.title.clone(),
                    age: hit.age.clone(),
                    is_current: true,
                });
            }
        }
        for s in sessions {
            if rows.iter().any(|r| r.id == s.id) {
                continue;
            }
            if rows.len() == RECENT_CAP {
                break;
            }
            rows.push(RecentSession {
                id: s.id,
                title: s.title,
                age: s.age,
                is_current: false,
            });
        }
        rows.sort_by_key(|r| !r.is_current);
        self.recent = rows;
    }
}
