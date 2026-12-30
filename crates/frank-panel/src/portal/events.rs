//! The live stream a page keeps open (`GET /api/events`). One stream per page: it sends the rows a
//! tab changed, the tabs that were touched, and whether Frank is up. The feed, the touch marks and
//! the row marks share one lock and one condvar, so a stream wakes on any of them.
//!
//! A tab's rows are computed at most once per feed state and at most once per `panel.sampleMs`,
//! unless a module asked for them now with `Changes::rows`. Every stream reads the same result, and
//! only the tabs some stream shows are computed. Rows are computed outside the lock, by one stream:
//! the others that need the same rows wait for it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use frank_rpc::panel as http;
use frank_rpc::panel::Request;
use frank_rpc::panel::wire::PanelState;
use serde_json::{Map, Value, json};

use super::{Portal, TABS, Tab, sign_in};
use crate::tabs::portal_theme;

const STREAM_TYPE: &str = "text/event-stream; charset=utf-8";
const KEEPALIVE: &str = ": keep-alive\n\n";
const KEEPALIVE_WRITE_GAP_MS: u64 = 1;
/// The `theme` event's payload when the page should keep its shipped stylesheet.
const NO_THEME: &str = "/*none*/";

/// The feed, the change marks, what the open streams show and the rows last computed.
#[derive(Default)]
struct Hub {
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Default)]
struct State {
    feed: Option<Arc<PanelState>>,
    /// Counts every set of the feed, so rows are known to belong to one state.
    generation: u64,
    /// Counts every `Changes::rows`: a request to compute the rows again now.
    forced: u64,
    /// The newest feed state a page load has read. Rows older than it are never sent.
    loaded: u64,
    /// How many times each tab was touched.
    touches: BTreeMap<String, u64>,
    /// How many streams are open, also one that shows no tab with rows.
    streams: usize,
    /// The tab and what follows its colon, for each open stream's request.
    shown: Vec<(String, String)>,
    /// The rows of each tab as last computed.
    rows: BTreeMap<&'static str, Cached>,
    /// The feed state and the forced count each tab's rows are being computed for now.
    in_flight: BTreeMap<&'static str, (u64, u64)>,
}

/// One tab's rows, with the feed state and the forced count they were computed for.
struct Cached {
    generation: u64,
    forced: u64,
    at: Instant,
    rows: Arc<Vec<(String, Value)>>,
}

/// What a stream saw at one moment, to compare against the hub later.
struct Snapshot {
    generation: u64,
    forced: u64,
    feed: Option<Arc<PanelState>>,
    touches: BTreeMap<String, u64>,
}

/// The daemon's live document, as the portal reads it.
pub struct FeedCell {
    hub: Arc<Hub>,
}

/// Marks that a tab's data changed, so open pages fetch it again.
pub struct Changes {
    hub: Arc<Hub>,
}

/// The feed cell and the change marks of one portal, sharing their hub.
pub fn cells() -> (FeedCell, Changes) {
    let hub = Arc::new(Hub::default());
    (
        FeedCell {
            hub: Arc::clone(&hub),
        },
        Changes { hub },
    )
}

impl FeedCell {
    /// The live document now, or `None` while Frank is not running.
    pub fn now(&self) -> Option<Arc<PanelState>> {
        self.hub.lock().feed.clone()
    }

    /// Replaces the live document and wakes every open stream. A set that leaves the document as it
    /// was wakes nobody: while Frank is away the feed is set to `None` on every retry, and waking the
    /// streams for nothing would keep them from ever reaching a write or a keep-alive.
    pub fn set(&self, state: Option<Arc<PanelState>>) {
        let mut inner = self.hub.lock();
        let unchanged = match (&inner.feed, &state) {
            (None, None) => true,
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            _ => false,
        };
        if unchanged {
            return;
        }
        inner.feed = state;
        inner.generation += 1;
        self.hub.wake.notify_all();
    }

    /// Records that a page load has just been answered from the live document: rows computed from an
    /// older state are not sent after this.
    pub fn mark_loaded(&self) {
        let mut inner = self.hub.lock();
        inner.loaded = inner.generation;
    }

    /// Whether a page is open: every page keeps one stream while it is in sight.
    pub fn watched(&self) -> bool {
        self.hub.lock().streams > 0
    }

    /// What the open pages ask of tab `tab`: what follows its colon in each request, "" for none.
    pub fn shown(&self, tab: &str) -> Vec<String> {
        self.hub
            .lock()
            .shown
            .iter()
            .filter(|(name, _)| name == tab)
            .map(|(_, arg)| arg.clone())
            .collect()
    }
}

impl Changes {
    /// Marks tab `name` changed: open pages that show it fetch it again.
    pub fn touch(&self, name: &str) {
        let mut inner = self.hub.lock();
        *inner.touches.entry(name.to_owned()).or_default() += 1;
        self.hub.wake.notify_all();
    }

    /// Runs the open streams' `rows` again now, without a touch and without waiting for the sample.
    pub fn rows(&self) {
        let mut inner = self.hub.lock();
        inner.forced += 1;
        self.hub.wake.notify_all();
    }
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn snapshot(&self) -> Snapshot {
        let state = self.lock();
        Snapshot {
            generation: state.generation,
            forced: state.forced,
            feed: state.feed.clone(),
            touches: state.touches.clone(),
        }
    }

    /// Waits until a rows request or a touch differs from `seen`, or `timeout` passes. With `feed`, a
    /// new feed state ends the wait too. True when something differs.
    fn wait(&self, seen: &Snapshot, timeout: Duration, feed: bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if (feed && state.generation != seen.generation)
                || state.forced != seen.forced
                || state.touches != seen.touches
            {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            state = self
                .wake
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// Holds one open stream's place in `State::streams` and its entries in `State::shown` until the stream ends.
struct Watch {
    hub: Arc<Hub>,
    entries: Vec<(String, String)>,
}

impl Watch {
    fn new(hub: Arc<Hub>, entries: Vec<(String, String)>) -> Watch {
        {
            let mut inner = hub.lock();
            inner.streams += 1;
            inner.shown.extend(entries.iter().cloned());
        }
        Watch { hub, entries }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut inner = self.hub.lock();
        inner.streams -= 1;
        for entry in &self.entries {
            if let Some(at) = inner.shown.iter().position(|shown| shown == entry) {
                inner.shown.remove(at);
            }
        }
    }
}

/// Holds one build's mark in `State::in_flight` until the build ends, also by a panic, and then
/// wakes the streams that wait for its rows. Dropping it takes the hub's lock.
struct Building<'a> {
    hub: &'a Hub,
    tab: &'static str,
    key: (u64, u64),
}

impl Drop for Building<'_> {
    fn drop(&mut self) {
        let mut inner = self.hub.lock();
        // A build for another state may have put its own mark here since: that one stays.
        if inner.in_flight.get(self.tab) == Some(&self.key) {
            inner.in_flight.remove(self.tab);
        }
        self.hub.wake.notify_all();
    }
}

/// What one stream last sent: the feed up or down, each tab's rows and each tab's touch count.
#[derive(Default)]
struct Sent {
    up: Option<bool>,
    rows: BTreeMap<&'static str, BTreeMap<String, Value>>,
    touches: BTreeMap<String, u64>,
}

/// The answer to `GET /api/events`. `show` names the tabs whose rows the stream sends.
pub fn stream(portal: &Arc<Portal>, request: &Request) -> http::Reply {
    let tabs = requested(request);
    let entries = tabs
        .iter()
        .map(|(tab, arg)| (tab.name.to_owned(), arg.clone()))
        .collect();
    let watch = Watch::new(Arc::clone(&portal.feed.hub), entries);
    // Touches from before this stream opened are the page's own load, not news for it.
    let sent = Sent {
        touches: portal.feed.hub.lock().touches.clone(),
        ..Sent::default()
    };
    // What `sign_in::stop` reads of the request: the method, path, headers and peer. The body is
    // not kept, and no route is answered from a stream.
    let mut gate = request.clone();
    gate.query = Vec::new();
    gate.body = Vec::new();
    let portal = Arc::clone(portal);
    http::Reply {
        status: "200 OK",
        kind: STREAM_TYPE,
        headers: vec![("Cache-Control", "no-cache".to_owned())],
        body: http::Body::Stream(Box::new(move |out: &mut dyn Write| {
            let _watch = watch;
            run(&portal, &tabs, &gate, sent, out)
        })),
    }
}

/// The tabs a request's `show` names, each with what follows its colon. Only tabs with rows count.
fn requested(request: &Request) -> Vec<(&'static Tab, String)> {
    let Some(show) = request.query("show") else {
        return Vec::new();
    };
    show.split(',')
        .filter_map(|entry| {
            let entry = entry.trim();
            let (name, arg) = entry.split_once(':').unwrap_or((entry, ""));
            let tab = TABS
                .iter()
                .find(|tab| tab.name == name && tab.rows.is_some())?;
            Some((tab, arg.to_owned()))
        })
        .collect()
}

/// Writes the stream until a write fails, which is when the page has gone, or until the device that
/// opened it is signed out.
fn run(
    portal: &Portal,
    tabs: &[(&'static Tab, String)],
    gate: &Request,
    mut sent: Sent,
    out: &mut dyn Write,
) -> io::Result<()> {
    let hub = &portal.feed.hub;
    let sample = Duration::from_millis(portal.settings.sample_ms);
    // When this stream last wrote, event or keep-alive. A wake that sends nothing does not move it,
    // so a page that has gone is found by the next keep-alive even while the feed keeps changing.
    let mut quiet_since = Instant::now();
    let mut theme_sent: Option<String> = None;
    let mut theme_at = Instant::now();
    loop {
        if sign_in::stop(portal, gate).is_some() {
            return Ok(());
        }
        let snap = hub.snapshot();
        let mut wrote = false;
        if Instant::now() >= theme_at {
            if let Ok(theme) = portal_theme::resolve(&portal.agent_dir)
                && theme_sent.as_ref() != Some(&theme.css)
            {
                write!(out, "event: theme\n")?;
                if theme.css.is_empty() {
                    // An empty data line dispatches nothing, so the page is told to drop its rule.
                    write!(out, "data: {NO_THEME}\n\n")?;
                } else {
                    for line in theme.css.lines() {
                        write!(out, "data: {line}\n")?;
                    }
                    write!(out, "\n")?;
                }
                theme_sent = Some(theme.css);
                wrote = true;
            }
            theme_at = Instant::now() + sample;
        }
        let up = snap.feed.is_some();
        if sent.up != Some(up) {
            event(out, if up { "up" } else { "down" }, &json!({}))?;
            sent.up = Some(up);
            wrote = true;
        }
        // The time until the first held result is a sample old, when one is held that old.
        let mut behind: Option<Duration> = None;
        if let Some(state) = &snap.feed {
            for (tab, _) in tabs {
                let Some(compute) = tab.rows else {
                    continue;
                };
                let (rows, stale) = cached_rows(portal, tab.name, compute, &snap, state, sample);
                behind = [behind, stale].into_iter().flatten().min();
                wrote |= send_rows(out, &mut sent, tab.name, &rows)?;
            }
        }
        for (name, count) in &snap.touches {
            if sent.touches.get(name) != Some(count) {
                event(out, "touch", &json!({ "tab": name }))?;
                sent.touches.insert(name.clone(), *count);
                wrote = true;
            }
        }
        if wrote {
            quiet_since = Instant::now();
        }
        if let Some(left) = behind {
            // The held rows are computed again once they are a sample old. A forced rows build or a
            // touch comes sooner, and a new feed state waits for that.
            hub.wait(&snap, left, false);
        } else {
            let quiet = quiet_since.elapsed();
            if quiet < sample && hub.wait(&snap, sample - quiet, true) {
                continue;
            }
            keep_alive(out)?;
            quiet_since = Instant::now();
        }
    }
}

/// Writes a keep-alive and finds whether the page is still there. The first write to a socket whose page
/// has closed still succeeds (the peer's kernel answers it with a reset), so a second write a moment
/// later is what reports the page gone; without it a closed stream would hold its thread and two
/// descriptors until the next keep-alive.
fn keep_alive(out: &mut dyn Write) -> io::Result<()> {
    out.write_all(KEEPALIVE.as_bytes())?;
    std::thread::sleep(Duration::from_millis(KEEPALIVE_WRITE_GAP_MS));
    out.write_all(KEEPALIVE.as_bytes())
}

/// Sends the rows of one tab that differ from what this stream last sent. The first send of a tab
/// always goes out, even when empty, so the page knows the tab has loaded. True when it wrote.
fn send_rows(
    out: &mut dyn Write,
    sent: &mut Sent,
    tab: &'static str,
    rows: &[(String, Value)],
) -> io::Result<bool> {
    let first = !sent.rows.contains_key(tab);
    let seen = sent.rows.entry(tab).or_default();
    let current: BTreeSet<&str> = rows.iter().map(|(id, _)| id.as_str()).collect();
    let gone: Vec<String> = seen
        .keys()
        .filter(|id| !current.contains(id.as_str()))
        .cloned()
        .collect();
    for id in &gone {
        seen.remove(id);
    }
    let mut set = Map::new();
    for (id, value) in rows {
        if seen.get(id) != Some(value) {
            seen.insert(id.clone(), value.clone());
            set.insert(id.clone(), value.clone());
        }
    }
    if !first && set.is_empty() && gone.is_empty() {
        return Ok(false);
    }
    event(
        out,
        "rows",
        &json!({ "tab": tab, "set": set, "gone": gone }),
    )?;
    Ok(true)
}

/// The rows of tab `name`. A held result is returned only when it is at least as new as the last
/// page load, so a stream never sends rows older than a document a page holds. Among those, a result
/// for the snapshot's state, or a forced result, is returned; a result for an older state is kept
/// until it is a sample old: until then it is returned with the time left, so the caller waits
/// before asking again. Otherwise the rows are computed from the live document, and that is held. While
/// another stream computes them for that same document and forced count, this one waits for its result.
fn cached_rows(
    portal: &Portal,
    name: &'static str,
    compute: fn(&Portal, &PanelState) -> Vec<(String, Value)>,
    snap: &Snapshot,
    state: &Arc<PanelState>,
    sample: Duration,
) -> (Arc<Vec<(String, Value)>>, Option<Duration>) {
    let hub = &portal.feed.hub;
    let mut inner = hub.lock();
    let (doc, generation, forced) = loop {
        if let Some(cached) = inner.rows.get(name)
            && cached.forced >= snap.forced
            && cached.generation >= inner.loaded
        {
            if cached.generation >= snap.generation {
                return (Arc::clone(&cached.rows), None);
            }
            let age = cached.at.elapsed();
            if age < sample {
                return (Arc::clone(&cached.rows), Some(sample - age));
            }
        }
        // The live document and its counts are read together with the mark, so the rows say which state
        // they show and a stream waits only for the rows it would compute itself.
        let (doc, generation, forced) = match &inner.feed {
            Some(feed) => (Arc::clone(feed), inner.generation, inner.forced),
            None => (Arc::clone(state), snap.generation, inner.forced),
        };
        if inner.in_flight.get(name) != Some(&(generation, forced)) {
            inner.in_flight.insert(name, (generation, forced));
            break (doc, generation, forced);
        }
        inner = hub.wake.wait(inner).unwrap_or_else(PoisonError::into_inner);
    };
    drop(inner);
    // Declared before the lock that stores the rows, so it is dropped after that lock is released.
    let _building = Building {
        hub,
        tab: name,
        key: (generation, forced),
    };
    let rows = Arc::new(compute(portal, &doc));
    let mut inner = hub.lock();
    // Counters only grow, so a held result that is newer in either count was computed after this one
    // began: it stays, and this older result is only returned to its own stream.
    let newer = inner
        .rows
        .get(name)
        .is_some_and(|cached| cached.generation > generation || cached.forced > forced);
    if !newer {
        inner.rows.insert(
            name,
            Cached {
                generation,
                forced,
                at: Instant::now(),
                rows: Arc::clone(&rows),
            },
        );
    }
    (rows, None)
}

fn event(out: &mut dyn Write, name: &str, data: &Value) -> io::Result<()> {
    write!(out, "event: {name}\ndata: {data}\n\n")
}
