use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use super::service::Session;
use super::transport::lock;

/// Canonical checkout root, server row name, server argv, initialization options and payload limit.
/// The name stays in the key because a document's language id comes from it on first open, and the
/// options because the server reads them once, at initialize.
type Key = (PathBuf, String, Vec<String>, Option<String>, usize);

/// Weak, so the map never keeps a server alive: a slot lives while a tool set holds it.
static SERVERS: Mutex<BTreeMap<Key, Weak<Mutex<Slot>>>> = Mutex::new(BTreeMap::new());

pub(super) struct Slot {
    pub(super) session: Option<Session>,
    pub(super) last_used: Instant,
    pub(super) idle_stop: Duration,
    watching: bool,
}

fn key(
    root: &Path,
    name: &str,
    argv: &[String],
    options: Option<String>,
    max_payload: usize,
) -> Key {
    (
        root.to_path_buf(),
        name.to_owned(),
        argv.to_vec(),
        options,
        max_payload,
    )
}

/// The slot another holder already keeps for this checkout and server command; never adds one.
pub(super) fn running(
    root: &Path,
    name: &str,
    argv: &[String],
    options: Option<String>,
    max_payload: usize,
) -> Option<Arc<Mutex<Slot>>> {
    let key = key(root, name, argv, options, max_payload);
    lock(&SERVERS).get(&key).and_then(Weak::upgrade)
}

/// The slot for this checkout and server command, shared with every other live holder.
pub(super) fn shared(
    root: &Path,
    name: &str,
    argv: &[String],
    options: Option<String>,
    max_payload: usize,
) -> Arc<Mutex<Slot>> {
    let mut servers = lock(&SERVERS);
    servers.retain(|_, slot| slot.strong_count() > 0);
    let key = key(root, name, argv, options, max_payload);
    if let Some(slot) = servers.get(&key).and_then(Weak::upgrade) {
        return slot;
    }
    let slot = Arc::new(Mutex::new(Slot {
        session: None,
        last_used: Instant::now(),
        idle_stop: Duration::ZERO,
        watching: false,
    }));
    servers.insert(key, Arc::downgrade(&slot));
    slot
}

/// Starts the idle watch once per running server. The caller holds the slot's lock.
pub(super) fn arm(shared: &Arc<Mutex<Slot>>, slot: &mut Slot) {
    if slot.watching || slot.idle_stop.is_zero() {
        return;
    }
    let shared = Arc::downgrade(shared);
    thread::spawn(move || watch_idle(shared));
    // Set after the spawn, so a spawn that panics leaves the flag clear. The watch cannot run
    // until the caller's lock is released, so it never sees the flag unset.
    slot.watching = true;
}

// Sleeps until the server has been idle for its full idle_stop, then drops its session, which
// kills the server's process group. The watch ends when the server is gone or no longer idle-stopped.
fn watch_idle(shared: Weak<Mutex<Slot>>) {
    loop {
        let Some(strong) = shared.upgrade() else {
            return;
        };
        let mut slot = lock(&strong);
        if slot.session.is_none() || slot.idle_stop.is_zero() {
            slot.watching = false;
            return;
        }
        let elapsed = slot.last_used.elapsed();
        if elapsed >= slot.idle_stop {
            slot.session = None;
            slot.watching = false;
            return;
        }
        let wait = slot.idle_stop - elapsed;
        drop(slot);
        drop(strong);
        thread::sleep(wait);
    }
}
