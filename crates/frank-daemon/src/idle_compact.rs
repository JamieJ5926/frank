//! Compacting a loaded chat that has sat idle, with nobody waiting on it.
//!
//! `compaction.idleSecs` of 0 (the default) compacts nothing. Above 0, each idle tick sweeps the
//! loaded sessions. A chat is due when it has been idle that long, no turn runs or is queued, no
//! wake is owed, it is not a lane's, its context is at or over `compaction.idleThresholdTokens`, and
//! an entry has come after its last compaction. An attached client does not stop it: the open,
//! unattended chat is the main case. A chat compacts once per new entry, and a failed attempt is not
//! repeated until a new entry comes (`SessionEntry::idle_compacted_at`). That mark lives in memory, so
//! a reloaded session is tried once more.
//!
//! The sweep claims a due session at once, so the same tick's eviction and idle exit see it as
//! compacting and leave it. The compaction then runs on its own local task, through the chat hold
//! and the cancel token `/compact` uses. A message or command that arrives meanwhile cancels it and
//! waits for the chat back (`SessionEntry::yield_idle_compaction`), so it is answered, not refused.
//!
//! Steers held during an idle compaction are sent as the next turn when it ends
//! (`steer::deliver_held`). When a message or command cancelled it, that waiter sends them
//! instead, so the held turn never makes it busy; an open or attach leaves them to the end.
//!
//! The idle policy follows oh-my-pi's idle-maintenance (MIT, reference checkout at 4ad629ea): off by
//! default, a delay, and a token floor. No code is copied from it.

use std::rc::Rc;

use frank_panel_wire::SessionPhase;
use frank_settings::session::CompactionSettings;
use tokio_util::sync::CancellationToken;

use crate::registry::{Registry, SessionEntry};

/// Claim and start an idle compaction for each due session. Called on each idle tick, before the
/// eviction and the idle exit read the sessions.
pub fn sweep(registry: &Rc<Registry>) {
    for entry in registry.held_unordered() {
        if entry.compacting() || entry.running() || entry.queued() || entry.idle_secs() == 0 {
            continue;
        }
        let Some(chat) = entry.chat() else {
            continue;
        };
        let settings = match chat.compaction_settings() {
            Ok(settings) => settings,
            Err(error) => {
                eprintln!("frank-daemon: session {} idle compaction settings: {error:#}", entry.id());
                continue;
            }
        };
        if settings.idle_secs == 0 {
            continue;
        }
        let Some(marker) = due(&entry, &settings) else {
            continue;
        };
        entry.claim_idle_compaction(marker);
        let task = entry.clone();
        let owner = Rc::clone(registry);
        registry.track(crate::slow_step::spawn_named("idle_compact", async move {
            compact(&owner, &task).await;
        }));
    }
}

/// The marker of the state a session should be compacted on, `None` when it is not due.
fn due(entry: &SessionEntry, settings: &CompactionSettings) -> Option<String> {
    if settings.idle_secs == 0
        || entry.compacting()
        || entry.running()
        || entry.queued()
        || entry.idle_secs() < settings.idle_secs
    {
        return None;
    }
    let chat = entry.chat()?;
    if chat.wake_owed() || !matches!(entry.state(), SessionPhase::Idle | SessionPhase::Error | SessionPhase::CutOff) {
        return None;
    }
    let marker = match chat.idle_compaction_marker() {
        Ok(Some(marker)) => marker,
        Ok(None) => return None,
        Err(error) => {
            eprintln!("frank-daemon: session {} idle compaction: {error:#}", entry.id());
            return None;
        }
    };
    if entry.idle_compacted_at(&marker) {
        return None;
    }
    match chat.idle_context_tokens() {
        Ok(tokens) if tokens >= settings.idle_threshold_tokens => Some(marker),
        Ok(_) => None,
        Err(error) => {
            eprintln!("frank-daemon: session {} idle compaction: {error:#}", entry.id());
            None
        }
    }
}

/// Compact a claimed session through the chat hold and the cancel token `/compact` uses.
async fn compact(registry: &Rc<Registry>, entry: &Rc<SessionEntry>) {
    // Checked here, not at the sweep: a turn may have queued since, and a chat taken under a queued
    // turn would leave that turn with no chat.
    let hold = if entry.running() || entry.queued() {
        None
    } else {
        entry.take_chat()
    };
    let Some(chat) = hold else {
        entry.release_idle_compaction();
        // `deliver_held` keeps them while a turn or a command has the chat, and sends them when
        // the chat was only shared.
        deliver_unless_yielded(registry, entry);
        return;
    };
    let token = CancellationToken::new();
    entry.hold_cancel(token.clone());
    let outcome = chat.compact(None, &token).await;
    entry.release_cancel();
    entry.release_idle_compaction();
    let line = match outcome {
        Ok(_) => format!("session {} compacted while idle", entry.id()),
        Err(error) => format!("session {} idle compaction not made: {error:?}", entry.id()),
    };
    let _ = crate::log::write_line(&line);
    chat.put_back();
    deliver_unless_yielded(registry, entry);
}

/// Send the held steers as the next turn, unless a waiter cancelled the compaction and sends them.
fn deliver_unless_yielded(registry: &Rc<Registry>, entry: &Rc<SessionEntry>) {
    if !entry.idle_yielded() {
        crate::steer::deliver_held(registry, entry);
    }
}
