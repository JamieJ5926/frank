//! Dropping a session's chat from memory once no client has used it for a while.
//!
//! Memory stays low by evicting idle sessions, not by stopping the daemon: the descriptor and the
//! session file stay, so the next client touch loads the same session again. A session with a
//! running turn or an attached client is never evicted, because the turn would lose its chat and
//! the client would see the conversation it is watching unload. The panel feed is not such a
//! client: it follows every session and watches none, so it does not hold one loaded
//! (`SessionEntry::attached`).
//!
//! A session that owes itself a wake is not evicted either: a chat whose task child or background
//! job has not been collected holds that result in the chat, so dropping the chat loses it and the
//! wake that would deliver it. A running service in `session` mode owes none: dropping the chat is
//! how it ends, so it does not hold the session loaded (`Chat::wake_owed`).
//!
//! A chat with a live ask is not evicted either: its next round starts on the idle tick once the agent or the
//! model's allowance is free, and a dropped chat would lose that round.
//!
//! An unsaved (`--no-session`) chat with a conversation is not evicted: it has no file to load
//! again, so it stays until it is closed or the daemon restarts.
//!
//! `daemon.sessionIdleEvictSecs` of 0 keeps every chat, the same way `daemon.idleExitSecs` of 0
//! never exits.
//!
//! Source: old Frank `crates/frank_daemon/src/reaper.rs` and `stale_prune.rs` at b134a9536 for the
//! idle predicate. Reshaped: this drops one `Chat` per idle session rather than retiring a lane
//! and ending a lease, and the clock is the descriptor's last use so an unloaded session costs no
//! bookkeeping.

use frank_panel_wire::SessionPhase;

use frank_session::session::entries::AskPhase;

use crate::registry::Registry;

pub fn evict_idle(registry: &Registry) -> usize {
    let cap = registry.idle_evict_secs();
    if cap == 0 {
        return 0;
    }
    let mut evicted = 0;
    for entry in registry.held_unordered() {
        // A cut-off or failed last reply is not a running turn, so the session stays evictable.
        if !matches!(
            entry.state(),
            SessionPhase::Idle | SessionPhase::Error | SessionPhase::CutOff
        ) || entry.attached() > 0
            || entry.idle_secs() < cap
            || entry.chat().is_some_and(|chat| chat.wake_owed())
            // An open or waiting ask's next turn starts on the idle tick, and a paused ask awaiting
            // its allowance reset starts then too, so the chat stays loaded. A paused ask with no
            // allowance rest recorded wakes only when the user writes, which loads the chat again.
            || entry.chat().is_some_and(|chat| {
                chat.asks().asks.iter().any(|ask| {
                    ask.phase.is_live() && (ask.phase != AskPhase::Paused || ask.rest_until_ms.is_some())
                })
            })
            // An unsaved chat's history is only here: no file would bring it back.
            || (entry.descriptor().session_file.is_none()
                && entry.chat().is_some_and(|chat| chat.has_conversation().unwrap_or(true)))
            // Text accepted while a compaction held the chat (an inbox answer or a steer) awaits
            // admission and goes out as the next turn on the idle tick; unloading would lose it.
            || !entry.held_steers_empty()
        {
            continue;
        }
        if entry.unload() {
            evicted += 1;
        }
    }
    evicted
}
