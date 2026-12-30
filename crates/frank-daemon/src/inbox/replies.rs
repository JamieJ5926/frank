//! The root chat's assistant replies the Inbox tab's Replies folder lists, newest first. The first
//! fold walks the root's transcript backwards and reads only the messages the list needs, and each
//! later one walks on from the last entry it read, so a tick reads only what was written since.

use std::collections::VecDeque;

use frank_panel_wire::ReplyLine;
use frank_runtime::runtime::Chat;
use frank_session::session::compaction::assistant_text;
use frank_session::session::store::Role;
use frank_settings::inbox::InboxSettings;
use frank_types::{AssistantContent, AssistantMessage, Message};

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
        if self.walked.is_none() {
            if let Err(error) = self.first_walk(chat, keep) {
                eprintln!("frank-daemon: replies not read, retried on the next tick: {error:#}");
            }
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
                    if let Some(line) = reply_line(&entry.id, &reply) {
                        self.candidate = Some(line);
                    }
                }
                _ => {}
            }
            self.walked = Some(entry.id);
        }
        self.owed = false;
    }

    /// The walk of a whole transcript, newest first. A turn's finished reply is its latest one with
    /// text and no tool call, so no other reply, and no tool result, is read back, and the walk ends
    /// once `keep` finished replies are held.
    fn first_walk(&mut self, chat: &Chat, keep: usize) -> anyhow::Result<()> {
        let mut rows = VecDeque::new();
        let mut candidate = None;
        let mut walked = None;
        // Whether a user message follows the entries now being visited, and whether the turn they
        // belong to already gave its reply.
        let mut past_user = false;
        let mut taken = false;
        chat.visit_messages_newest_first(|id, role, calls, read| {
            walked.get_or_insert_with(|| id.to_owned());
            match role {
                // A custom message has the user's role and ends no turn.
                Role::User if matches!(read()?.message, Message::User(_)) => {
                    past_user = true;
                    taken = false;
                }
                Role::Assistant if !taken && !calls => {
                    if let Message::Assistant(reply) = read()?.message
                        && let Some(line) = reply_line(id, &reply)
                    {
                        taken = true;
                        if past_user {
                            rows.push_back(line);
                        } else {
                            candidate = Some(line);
                        }
                    }
                }
                _ => {}
            }
            Ok(!past_user || rows.len() < keep)
        })?;
        *self = Self {
            rows,
            candidate,
            walked,
            owed: false,
        };
        Ok(())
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

/// The row for `reply`, when it is a finished one: a reply that calls a tool is an interim step of
/// its turn, and one with no text says nothing.
fn reply_line(entry_id: &str, reply: &AssistantMessage) -> Option<ReplyLine> {
    let calls = reply
        .content
        .iter()
        .any(|block| matches!(block, AssistantContent::ToolCall(_)));
    let text = assistant_text(&reply.content);
    (!calls && !text.trim().is_empty()).then(|| ReplyLine {
        entry_id: entry_id.to_owned(),
        time_ms: reply.timestamp,
        text,
    })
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
