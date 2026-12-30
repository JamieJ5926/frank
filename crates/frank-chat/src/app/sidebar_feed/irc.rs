//! The IRC tab's rows, which the Work tab's Needs you section draws too: the session's `irc:relay`
//! entries and the daemon feed's recent hub sends, as old
//! Frank's `ChatLine` rows, so his own painter (`frank_sidebar::ui::tabs::irc`) draws each one's
//! time, from, to and body.
//!
//! The journal writer is `frank_tools_lanes::msg::irc::journal`, called by the `hub` tool for every send
//! it delivered. The feed's `irc` section is the hub ring `frank_tools_lanes::msg::Hub::note` keeps, which
//! also holds sends the journal does not, such as a `frank lane send` and a child report. The journal
//! writes the ring's id, so a send that is in both sources is one row. The ring holds a channel post once
//! per member under one id; it is one row here, `from → #channel`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use frank_session::session::SessionEntry;
use frank_sidebar::{ChatLine, ChatRole, IrcRelay};
use frank_panel_wire::{IrcChannel, IrcMessage, LaneInfo};

use super::super::{Chat, Ui};

/// The session id, the leaf, whether the mirror carries entries, and the feed's hub sends the rows
/// were built from, with the lane labels they were named by as (lane id, label).
type Key = (Option<String>, Option<String>, bool, Vec<IrcMessage>, Vec<(String, String)>);

thread_local! {
    /// The key and rows last handed to the tab. A paint over the same key rebuilds nothing.
    static CACHE: RefCell<(Key, Vec<ChatLine>)> =
        const { RefCell::new(((None, None, false, Vec::new(), Vec::new()), Vec::new())) };
}

pub(super) fn publish(ui: &Ui<'_>, chat: &Chat) {
    let feed = ui
        .document
        .as_ref()
        .and_then(|document| document.irc.clone())
        .unwrap_or_default();
    // The classic IRC tab is the only reader of these rows that calls this, and it draws hub names.
    let key = (chat.session_id(), chat.leaf_id(), chat.has_tree(), feed, Vec::new());
    CACHE.with_borrow_mut(|(cached, rows)| {
        // A session sitting off its leaf end (`/tree` at the root, a reset leaf) keeps its entries
        // with no leaf to name them, so those frames rebuild rather than trust the key.
        if *cached != key || key.1.is_none() {
            // The feed's row of a channel post also counts the members it missed, so it is the one drawn.
            let posts: HashSet<&str> =
                key.3.iter().filter(|message| message.channel.is_some()).map(|message| message.id.as_str()).collect();
            let session: Vec<ChatLine> = chat
                .tree()
                .iter()
                .filter_map(line)
                .filter(|row| !row.irc.as_ref().is_some_and(|relay| posts.contains(relay.id.as_str())))
                .collect();
            let known: HashSet<String> = session
                .iter()
                .filter_map(|row| row.irc.as_ref().map(|relay| relay.id.clone()))
                .collect();
            let mut merged = session;
            merged.extend(
                feed_rows(&key.3)
                    .into_iter()
                    .filter(|row| !row.irc.as_ref().is_some_and(|relay| known.contains(&relay.id))),
            );
            merged.sort_by_key(|row| row.ts_ms);
            store(cached, rows, key.clone(), merged);
        }
    });
}

/// The daemon feed's sends alone, as `frank panel` hands them over: the caller has no `Chat` to read
/// the session journal from.
pub(super) fn publish_feed(ui: &Ui<'_>) {
    let feed = ui
        .document
        .as_ref()
        .and_then(|document| document.irc.as_deref())
        .unwrap_or_default();
    let redesign = frank_sidebar::is_redesign();
    let labels = lane_labels(&ui.daemon_lanes, redesign);
    CACHE.with_borrow_mut(|(cached, rows)| {
        let same_labels = cached.4.len() == labels.clone().count()
            && cached.4.iter().zip(labels.clone()).all(|((id, label), (lane, name))| id == lane && label == name);
        if cached.0.is_none() && cached.1.is_none() && !cached.2 && cached.3 == feed && same_labels {
            return;
        }
        let labels: Vec<(String, String)> = labels.map(|(id, label)| (id.to_owned(), label.to_owned())).collect();
        let next = named_rows(feed, &ui.daemon_lanes, redesign);
        // The key names no session, so the IRC tab's next `publish` sees another key and rebuilds its
        // merged rows.
        store(cached, rows, (None, None, false, feed.to_vec(), labels), next);
    });
}

/// The daemon feed's sends as both hosts draw them without a session journal: the docked column and
/// `frank panel` or `frank --tab` (`tab_mode::publish`). `redesign` is the caller's to say, since
/// `frank_sidebar::is_redesign` answers only on the thread that draws.
pub(crate) fn named_rows(messages: &[IrcMessage], lanes: &[LaneInfo], redesign: bool) -> Vec<ChatLine> {
    let mut rows = feed_rows(messages);
    name_by_label(&mut rows, lane_labels(lanes, redesign));
    rows
}

/// The (id, label) of each labelled lane under the redesign, whose Work tab names agents as its mail
/// rows do. None under classic, where these rows are the IRC tab's and it draws hub names.
fn lane_labels(lanes: &[LaneInfo], redesign: bool) -> impl Iterator<Item = (&str, &str)> + Clone {
    let lanes = if redesign { lanes } else { &[] };
    lanes.iter().filter_map(|lane| Some((lane.id.as_str(), lane.label.as_deref()?)))
}

/// Names each row's sender and recipient by its lane's label. A name with no labelled lane, a channel
/// included, stays the hub name.
fn name_by_label<'a>(rows: &mut [ChatLine], labels: impl Iterator<Item = (&'a str, &'a str)> + Clone) {
    for relay in rows.iter_mut().filter_map(|row| row.irc.as_mut()) {
        for name in [&mut relay.from, &mut relay.to] {
            if let Some((_, label)) = labels.clone().find(|(id, _)| id == name) {
                label.clone_into(name);
            }
        }
    }
}

/// Caches `key` with its rows and hands the rows over when they changed.
fn store(cached: &mut Key, rows: &mut Vec<ChatLine>, key: Key, next: Vec<ChatLine>) {
    *cached = key;
    if *rows != next {
        *rows = next;
        frank_sidebar::set_irc_rows(rows.clone());
    }
}

/// One session entry as the row old Frank's scene built for it
/// (`crates/sidebar/scene.rs:483-500`).
fn line(entry: &SessionEntry) -> Option<ChatLine> {
    let SessionEntry::Unknown(unknown) = entry else {
        return None;
    };
    if unknown.rest.get("customType")?.as_str()? != frank_tools_lanes::msg::irc::CUSTOM_TYPE {
        return None;
    }
    let content = unknown.rest.get("content")?.as_str()?;
    let mut relay = IrcRelay::parse(content)?;
    if let Some(channel) = frank_tools_lanes::msg::irc::channel(content) {
        relay.to = channel_name(&channel);
    }
    // The journal only writes delivered sends.
    relay.body = format!("{} [delivered]", relay.body);
    Some(ChatLine {
        role: ChatRole::System,
        text: content.to_owned(),
        tool: None,
        ts_ms: Some(relay.ts_ms),
        prompt: false,
        irc: Some(relay),
    })
}

/// One send as the tab draws it: a direct message, or a channel post with its members counted.
struct Sent<'a> {
    /// A post's first delivered entry, or its first entry when it reached no one.
    message: &'a IrcMessage,
    members: usize,
    missed: usize,
}

/// The daemon feed's `irc` section as the tab's rows, oldest first, under their hub names.
fn feed_rows(messages: &[IrcMessage]) -> Vec<ChatLine> {
    let mut sends: Vec<Sent<'_>> = Vec::with_capacity(messages.len());
    let mut posts: HashMap<&str, usize> = HashMap::new();
    for message in messages {
        let missed = usize::from(!message.delivered);
        if message.channel.is_some() {
            if let Some(&at) = posts.get(message.id.as_str()) {
                let sent = &mut sends[at];
                if !sent.message.delivered {
                    sent.message = message;
                }
                sent.members += 1;
                sent.missed += missed;
                continue;
            }
            posts.insert(message.id.as_str(), sends.len());
        }
        sends.push(Sent { message, members: 1, missed });
    }
    let mut rows: Vec<ChatLine> = sends.iter().map(feed_line).collect();
    rows.sort_by_key(|row| row.ts_ms);
    rows
}

/// A channel as a row names it: `#name`, or `#room/name` outside the default room.
fn channel_name(channel: &IrcChannel) -> String {
    let name = channel.name.trim_start_matches('#');
    match &channel.room {
        Some(room) => format!("#{room}/{name}"),
        None => format!("#{name}"),
    }
}

/// One hub send from the daemon feed, shaped as the `irc:relay` row `line` builds.
fn feed_line(sent: &Sent<'_>) -> ChatLine {
    let message = sent.message;
    let to = match &message.channel {
        None => message.to.clone(),
        // The count goes here because the Work tab's readers match a body that ends in ` [delivered]`.
        Some(channel) if message.delivered && sent.missed > 0 => {
            format!("{} ({} of {} missed)", channel_name(channel), sent.missed, sent.members)
        }
        Some(channel) => channel_name(channel),
    };
    let body = match (message.delivered, &message.reason) {
        (true, _) => format!("{} [delivered]", message.body),
        (false, Some(reason)) => format!("{} [failed: {reason}]", message.body),
        (false, None) => format!("{} [failed]", message.body),
    };
    ChatLine {
        role: ChatRole::System,
        text: body.clone(),
        tool: None,
        ts_ms: Some(message.ts_ms),
        prompt: false,
        irc: Some(IrcRelay {
            id: message.id.clone(),
            from: message.from.clone(),
            to,
            body,
            reply_to: None,
            ts_ms: message.ts_ms,
        }),
    }
}

