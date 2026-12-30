//! The root's view of agent messages on the hub.
//!
//! Lifted from the old Frank at earlier Frank commit b134a9536:
//! `crates/frank_chat/src/root_inbox.rs` (peek cursor, seed on the first call,
//! one card per envelope) and `irc_relay.rs` (`card_text`). The view only
//! peeks: it never acks mail, so the root's own `hub wait` still receives every
//! message. It holds no chat state and draws nothing: root mail reaches the
//! transcript only as `<mail-pointers>` rows (`pointers`).
//!
//! Messages between two lanes of the chat's own tree reach no inbox of the root, so they come from the
//! daemon's panel document instead (`AgentTraffic`).
//!
//! A settled child result becomes an `Entry::Message` card through `message`, the one constructor.

use std::collections::{HashMap, HashSet};

use frank_lanes::children::ChildResult;
use frank_panel_wire::{AgentOrigin, IrcMessage, PanelState, SessionPhase};
use frank_tools_lanes::msg::{Hub, presence};
use frank_theme::chat_theme;
use frank_tui::utils::{fill_template, normalize_terminal_output, strip_terminal_sequences};
use frank_tui_chat::chat::model::{AgentNote, MailPointer};
use frank_tui_chat::chat::{AgentMessage, Badge, Entry};

/// Tracks the root's place in its hub inbox, and the sender of the newest envelope it has seen.
#[derive(Debug, Default)]
pub struct HubView {
    last_shown: u64,
    last_from: Option<String>,
    started: bool,
}

impl HubView {
    pub fn new() -> Self {
        Self::default()
    }

    /// Moves the cursor past the root mail that arrived since the last call, records the sender of
    /// the newest of it, and returns how many envelopes arrived.
    ///
    /// The first call that succeeds seeds the cursor at the newest envelope and returns 0, so mail
    /// that predates the view does not count. A failed read returns 0 and leaves the cursor where it
    /// was, so the next call retries.
    pub fn poll(&mut self, hub: &Hub) -> usize {
        let root = hub.root();
        if !self.started {
            if let Ok(newest) = newest_seq(hub, &root) {
                self.last_shown = newest;
                self.started = true;
            }
            return 0;
        }
        let Ok(fresh) = hub.inbox(&root, Some(self.last_shown), None, true) else {
            return 0;
        };
        if let Some(newest) = fresh.last() {
            self.last_shown = newest.seq;
            self.last_from = Some(newest.from.clone());
        }
        fresh.len()
    }

    /// The sender of the newest envelope the view has polled, the target of a `/reply`.
    pub fn last_from(&self) -> Option<&str> {
        self.last_from.as_deref()
    }
}

/// Tracks which hub sends of the daemon's panel document the chat has read, and which lanes are its
/// own: the ones its session started, and the ones under those.
#[derive(Debug, Default)]
pub struct AgentTraffic {
    /// The session the rest was read for. A different one starts over.
    session: Option<String>,
    /// The ids of the sends in the last document.
    seen: HashSet<String>,
    /// The lane ids of the session's tree. A lane stays once it is in, so it is still known after the
    /// row that placed it has left the document.
    tree: HashSet<String>,
}

impl AgentTraffic {
    /// The delivered messages between two lanes of `session`'s tree that arrived since the last
    /// document, oldest first. A session's first document marks its messages read and gives none, so
    /// nothing from before the chat opened is drawn. `root` is the hub's root name: its mail is left
    /// out. `children` are the session's `task` children.
    pub fn poll(
        &mut self,
        session: Option<&str>,
        root: &str,
        children: &[ChildResult],
        feed: &PanelState,
    ) -> Vec<AgentNote> {
        let messages = feed.irc.as_deref().unwrap_or_default();
        let opened = session.is_none() || self.session.as_deref() != session;
        if opened {
            self.session = session.map(str::to_owned);
            self.tree.clear();
        }
        if let Some(session) = session {
            self.grow_tree(session, children, feed);
        }
        let fresh: Vec<&IrcMessage> = messages
            .iter()
            .filter(|message| {
                !opened
                    && message.delivered
                    && message.from != root
                    && message.to != root
                    && !self.seen.contains(&message.id)
            })
            .collect();
        self.seen = messages.iter().map(|message| message.id.clone()).collect();
        if fresh.is_empty() {
            return Vec::new();
        }
        let names = self.names(children, feed);
        fresh
            .into_iter()
            .filter_map(|message| {
                let from = names.get(message.from.as_str())?;
                let to = names.get(message.to.as_str())?;
                let text = strip_terminal_sequences(&normalize_terminal_output(&message.body));
                Some(AgentNote {
                    from: (*from).to_owned(),
                    to: (*to).to_owned(),
                    text: text.trim().to_owned(),
                })
            })
            .collect()
    }

    /// Whether `lane` is in the session's tree, as of the last document.
    pub fn owns(&self, lane: &str) -> bool {
        self.tree.contains(lane)
    }

    /// Adds the lanes the document places in `session`'s tree: its `task` children, every lane under
    /// one already in, and the lane that revived one. A lane with no parent names only the directory
    /// of the session it belongs to, so it counts when `session` is the one loaded session there.
    fn grow_tree(&mut self, session: &str, children: &[ChildResult], feed: &PanelState) {
        self.tree
            .extend(children.iter().filter_map(|child| child.lane.clone()));
        // The lanes other sessions' `task` calls started.
        let mut others: HashSet<&str> = HashSet::new();
        for agent in feed.agents.iter().flatten() {
            let (AgentOrigin::Task, Some(lane)) = (&agent.origin, agent.lane.as_deref()) else {
                continue;
            };
            if agent.parent.as_deref() == Some(session) {
                self.tree.insert(lane.to_owned());
            } else {
                others.insert(lane);
            }
        }
        let sessions = feed.sessions.as_deref().unwrap_or_default();
        let project = sessions
            .iter()
            .find(|row| row.id == session)
            .map(|row| row.project.as_str())
            .filter(|project| {
                !sessions.iter().any(|row| {
                    row.id != session && row.project == *project && row.state != SessionPhase::Unloaded
                })
            });
        // Lanes arrive in admission order, so a parent is in the tree before its children are read.
        for lane in feed.lanes.iter().flatten() {
            let placed = match lane.parent.as_deref() {
                Some(parent) => parent == session || self.tree.contains(parent),
                None => {
                    project.is_some()
                        && lane.session_cwd.as_deref() == project
                        && !lane.is_peer()
                        && !others.contains(lane.id.as_str())
                }
            };
            let revived = lane
                .revived_from
                .as_deref()
                .is_some_and(|replaced| self.tree.contains(replaced));
            if (placed || revived) && lane.id != session {
                self.tree.insert(lane.id.clone());
            }
        }
    }

    /// The name to show for each hub name of the tree's lanes. The hub knows a lane by its id, and a
    /// `task` child by the id its call gave it, which is its lane's label. A name that a lane outside
    /// the tree has too is left out, since the message may be that lane's.
    fn names<'a>(
        &self,
        children: &'a [ChildResult],
        feed: &'a PanelState,
    ) -> HashMap<&'a str, &'a str> {
        let mut names: HashMap<&str, &str> = children
            .iter()
            .filter(|child| child.lane.is_some())
            .map(|child| (child.id.as_str(), child.id.as_str()))
            .collect();
        let mut outside: Vec<&str> = Vec::new();
        for lane in feed.lanes.iter().flatten() {
            let hub_names = std::iter::once(lane.id.as_str()).chain(lane.label.as_deref());
            if self.tree.contains(&lane.id) {
                let shown = lane.display_name.as_deref().unwrap_or(&lane.id);
                names.extend(hub_names.map(|name| (name, shown)));
            } else {
                outside.extend(hub_names);
            }
        }
        for name in outside {
            names.remove(name);
        }
        names
    }
}

/// The rows of a `<mail-pointers>` user record, which the root's wake sends for mail that arrived
/// while it was not reading: one `Pointers` entry holding a line per `<mail-pointer>` and one for
/// `<mail-pointer-more>`. `None` for any other text, or a record with a malformed line, which then
/// draws as the plain user text it is.
pub fn pointers(text: &str) -> Option<Entry> {
    let body = text.strip_prefix("<mail-pointers>")?;
    let mut rows = Vec::new();
    for line in body.lines() {
        if let Some(rest) = line.strip_prefix("<mail-pointer-more ") {
            let count = attr(rest, "count")?;
            rows.push(MailPointer {
                id: None,
                text: format!("› {count} more in hub inbox"),
            });
        } else if let Some(rest) = line.strip_prefix("<mail-pointer ") {
            let (head, excerpt) = rest.split_once('>')?;
            let excerpt = excerpt.strip_suffix("</mail-pointer>")?;
            let from = attr(head, "from")?;
            let seq = attr(head, "seq")?;
            let bytes = attr(head, "bytes")?;
            rows.push(MailPointer {
                id: Some(format!("mail:{seq}")),
                text: format!("› mail from {from} · {bytes} B · #{seq}: {excerpt}"),
            });
        }
    }
    (!rows.is_empty()).then_some(Entry::Pointers(rows))
}

/// The value of attribute `name` in a tag's attribute text, such as `seq="3"`.
fn attr<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split(' ').find_map(|token| {
        token
            .strip_prefix(name)?
            .strip_prefix("=\"")?
            .strip_suffix('"')
    })
}

/// What a message card takes beside its body: the badge a settled child result shows when the
/// result did not succeed.
pub enum Tail {
    Result(Option<Badge>),
}

/// The one constructor for an agent message card, which draws a settled child result. A body that
/// opens with a verdict word (`agentVerdicts`) takes that word as its badge, and the `Tail::Result`
/// badge is the fallback when it does not.
pub fn message(
    id: String,
    head: String,
    time: String,
    body: &str,
    tail: Tail,
    texts: &chat_theme::Look,
) -> Entry {
    let Tail::Result(fallback) = tail;
    let (badge, body) = match verdict(body, texts) {
        Some((badge, rest)) => (Some(badge), rest),
        None => (fallback, body),
    };
    Entry::Message(AgentMessage {
        id,
        head,
        time,
        badge,
        body: body.trim().to_owned(),
    })
}

/// The verdict badge a body opens with, and the body without that word. The spaces after the word
/// go with it, and so does the line break when the word stood alone on its line.
fn verdict<'a>(body: &'a str, texts: &chat_theme::Look) -> Option<(Badge, &'a str)> {
    let body = body.trim_start();
    let word_end = body.find(char::is_whitespace).unwrap_or(body.len());
    let word = &body[..word_end];
    if !texts.agent_verdicts.iter().any(|v| v == word) {
        return None;
    }
    let failed = texts.agent_verdicts_failed.iter().any(|v| v == word);
    let rest = body[word_end..].trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    Some((
        Badge {
            word: word.to_owned(),
            failed,
        },
        rest,
    ))
}

/// The plain-text roster the `/agents` command prints.
pub fn presence_table(hub: &Hub) -> String {
    presence::table(&hub.roster())
}

/// The line for a message the hub delivered.
pub fn sent_line(to: &str, texts: &chat_theme::Look) -> String {
    fill_template(&texts.hub_sent, &[("to", to)])
}

/// The line for a message the hub accepted but did not deliver, which a finished agent causes.
pub fn undelivered_line(to: &str, reason: Option<&str>, texts: &chat_theme::Look) -> String {
    match reason {
        Some(reason) => fill_template(
            &texts.hub_undelivered_reason,
            &[("to", to), ("reason", reason)],
        ),
        None => fill_template(&texts.hub_undelivered, &[("to", to)]),
    }
}

/// The highest seq in the root's inbox. `inbox` caps each read at the history
/// limit, so the walk pages forward until a read comes back empty.
fn newest_seq(hub: &Hub, root: &str) -> Result<u64, String> {
    let mut cursor = 0;
    loop {
        let page = hub.inbox(root, Some(cursor), None, true)?;
        let Some(last) = page.last() else {
            return Ok(cursor);
        };
        cursor = last.seq;
    }
}
