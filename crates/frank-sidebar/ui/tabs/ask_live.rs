//! The live asks of the root chats the Work tab draws, published by the chat from the panel
//! document's `asks` section each time the Work tab draws. An ask that rests while agents or
//! builds run stays in sight here: how many are open and which, and which root chat each one is
//! of.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

/// One live ask as the Work tab lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    /// The ask's text, one line.
    pub text: String,
    /// `open`, `waiting` or `paused`.
    pub phase: String,
    /// How many times the user asked for it.
    pub times_asked: u32,
    /// The line the ask left when it paused, absent while it runs or waits.
    pub note: Option<String>,
    /// The root chat the ask belongs to, absent when no chat is known.
    pub chat: Option<String>,
}

static CACHE: OnceLock<RwLock<Vec<Ask>>> = OnceLock::new();
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Replaces the cache with the asks the host built for this paint.
pub fn publish(asks: Vec<Ask>) {
    let cache = CACHE.get_or_init(|| RwLock::new(Vec::new()));
    if let Ok(mut guard) = cache.write() {
        if *guard == asks {
            return;
        }
        *guard = asks;
        GENERATION.fetch_add(1, Ordering::Release);
    }
}

/// Count of publishes that changed the ask list. The tick compares this to repaint only on change.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// The live asks, oldest first.
pub fn snapshot() -> Vec<Ask> {
    let cache = CACHE.get_or_init(|| RwLock::new(Vec::new()));
    cache.read().map(|guard| guard.clone()).unwrap_or_default()
}
