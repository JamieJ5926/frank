//! The two-press guard: the first press of a guarded key arms a window, and a second press of the same
//! key inside it acts. The quit key asks this on an idle, empty chat, and the interrupt key while a
//! reply runs. pi and oh-my-pi guard quit the same way with a fixed 500 ms window (`handleCtrlC`,
//! `interactive-mode.ts` and `input-controller.ts`).

use std::time::{Duration, Instant};

/// The keys that take a second press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Guarded {
    /// The quit key, which leaves the chat.
    Quit,
    /// The interrupt key, which stops the running reply.
    Cancel,
}

/// One window, held by the key that armed it, so arming one key drops the other's first press.
#[derive(Debug, Default)]
pub(super) struct QuitConfirm {
    armed: Option<(Guarded, Instant)>,
}

/// What one press of the quit key does.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Press {
    /// The first press: the hint row draws and the chat stays open.
    Armed,
    /// The chat quits.
    Quit,
    /// The chat quits while a reply runs, and the daemon keeps that reply going.
    QuitLeavingReply,
}

impl QuitConfirm {
    /// Counts one press of the quit key at `now`. A reply running makes no difference to how many
    /// presses it takes, only to what the exit says.
    pub(super) fn press(&mut self, window: Duration, now: Instant, reply_running: bool) -> Press {
        if !self.confirms(Guarded::Quit, window, now) {
            Press::Armed
        } else if reply_running {
            Press::QuitLeavingReply
        } else {
            Press::Quit
        }
    }

    /// Counts one press of `key` at `now` and says whether it acts. A zero window, or a press inside
    /// the window the last press of the same key armed, acts; otherwise this press arms a new window.
    pub(super) fn confirms(&mut self, key: Guarded, window: Duration, now: Instant) -> bool {
        if window.is_zero() || self.waits_for(key, now) {
            self.armed = None;
            return true;
        }
        self.armed = Some((key, now + window));
        false
    }

    /// Opens the quit key's window at `now` without counting a press, for a press that did something
    /// else first (clearing a draft). A zero window stays closed.
    pub(super) fn arm(&mut self, window: Duration, now: Instant) {
        if !window.is_zero() {
            self.armed = Some((Guarded::Quit, now + window));
        }
    }

    /// Whether the quit key's window is open at `now`, so its hint row draws.
    pub(super) fn armed(&self, now: Instant) -> bool {
        self.waits_for(Guarded::Quit, now)
    }

    /// Whether a second press of `key` at `now` would act.
    pub(super) fn waits_for(&self, key: Guarded, now: Instant) -> bool {
        self.armed
            .is_some_and(|(armed, until)| armed == key && now < until)
    }

    /// When the open window ends, for the loop's timer; `None` while nothing is armed.
    pub(super) fn deadline(&self) -> Option<Instant> {
        self.armed.map(|(_, until)| until)
    }

    /// Closes the window, as any other key or the window's end does.
    pub(super) fn clear(&mut self) {
        self.armed = None;
    }
}
