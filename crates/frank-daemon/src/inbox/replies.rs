//! The root chat's assistant replies the Inbox tab's Replies folder lists, newest first. A fold walks
//! the root's transcript from the last entry it read, so a tick reads only what was written since.

use std::collections::VecDeque;

use frank_panel_wire::ReplyLine;
use frank_runtime::runtime::Chat;
use frank_session::session::compaction::assistant_text;
use frank_settings::inbox::InboxSettings;
use frank_types::{AssistantContent, Message};

use crate::feed::Source;
use crate::registry::{Registry, SessionEntry};

/// One root session's replies. `rows` holds the finished replies, newest first. `candidate` is the
/// latest reply with text and no tool call; it moves to `rows` once the next user message follows it.
/// `owed` is set when the transcript may have grown.
#[derive(Debug, Default)]
pub struct Replies {
    rows: VecDeque<ReplyLine>,
    candidate: Option<ReplyLine>,
    walked: Option<String>,
    pub(crate) owed: bool,
}

impl Replies {
    /// Reads the entries written after the last walk, when one is owed, and keeps the newest `keep`
    /// finished replies. A failed read is logged and stays owed, so the next tick retries it. A walk
    /// whose last entry a rewind removed starts over on the next tick.
    pub(crate) fn catch_up(&mut self, chat: &Chat, keep: usize) {
        if !self.owed {
            return;
        }
        let entries = match chat.message_entries_after(self.walked.as_deref()) {
            Ok(entries) => entries,
            // `entries_after` reports a missing id as `Entry {id} not found` (store.rs:2077), unwrapped.
            Err(error)
                if self
                    .walked
                    .as_deref()
                    .is_some_and(|walked| error.to_string() == format!("Entry {walked} not found")) =>
            {
                self.walked = None;
                self.rows.clear();
                self.candidate = None;
                self.owed = true;
                return;
            }
            Err(error) => {
                eprintln!("frank-daemon: replies not read, retried on the next tick: {error:#}");
                return;
            }
        };
        for entry in entries {
            match entry.message {
                Message::User(_) => {
                    if let Some(candidate) = self.candidate.take() {
                        self.rows.push_front(candidate);
                        self.rows.truncate(keep);
                    }
                }
                Message::Assistant(reply) => {
                    // A reply that calls a tool is an interim step of its turn, not a finished reply.
                    let calls = reply
                        .content
                        .iter()
                        .any(|block| matches!(block, AssistantContent::ToolCall(_)));
                    let text = assistant_text(&reply.content);
                    if !calls && !text.trim().is_empty() {
                        self.candidate = Some(ReplyLine {
                            entry_id: entry.id.clone(),
                            time_ms: reply.timestamp,
                            text,
                        });
                    }
                }
                _ => {}
            }
            self.walked = Some(entry.id);
        }
        self.owed = false;
    }

    /// The replies the list shows, newest first, at most `keep`. The candidate leads: it is always a
    /// reply with no tool call, so it is listed as soon as it is written.
    pub fn view(&self, keep: usize) -> Vec<ReplyLine> {
        self.candidate
            .iter()
            .chain(self.rows.iter())
            .take(keep)
            .cloned()
            .collect()
    }
}

/// The built-in `inbox` settings, for a feed built without settings.
fn builtin_inbox() -> InboxSettings {
    let defaults = frank_settings::defaults().expect("the built-in settings parse");
    defaults["inbox"]
        .clone()
        .try_into()
        .expect("the built-in inbox settings parse")
}

impl Source {
    /// The most root-chat replies the Replies folder lists, from `inbox.repliesKeep`. The built-in
    /// default without a host.
    fn replies_limit(&self) -> usize {
        let keep = self
            .replies_keep
            .unwrap_or_else(|| builtin_inbox().replies_keep);
        usize::try_from(keep).unwrap_or(usize::MAX)
    }

    /// Reads the replies a root chat wrote since its last walk, when one is owed.
    pub(crate) fn catch_up_replies(&mut self, registry: &Registry, focused: Option<&SessionEntry>) {
        // Only the root's transcript is walked: the Replies folder lists the root's replies.
        if let Some(entry) = focused
            && registry.lane_holding_id(entry.id()).is_none()
            && let Some(chat) = entry.chat()
        {
            let keep = self.replies_limit();
            if let Some(replies) = self.replies.get_mut(entry.id()) {
                replies.catch_up(&chat, keep);
            }
        }
    }

    /// The replies the list shows for `session`.
    pub(crate) fn replies_view(&self, session: &str) -> Vec<ReplyLine> {
        let keep = self.replies_limit();
        self.replies
            .get(session)
            .map_or_else(Vec::new, |replies| replies.view(keep))
    }
}
