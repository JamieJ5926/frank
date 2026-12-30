//! The IRC tab's rows. Old Frank's tab took its slice of the scene per frame from
//! `column::render_live(frame, area, active, irc)`; this crate's `draw` has no rows argument, so
//! the host replaces the whole list here before it paints. Replace-all: one call sets the list
//! and nothing merges. The list's version moves only when the list does, so the tab knows when the
//! lines it made from it are stale.

use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use crate::scene::ChatLine;

/// The list's version and its rows, under one lock so a reader gets the pair.
static ROWS: Mutex<(u64, Vec<ChatLine>)> = Mutex::new((0, Vec::new()));

/// Replaces the rows the IRC tab paints.
pub fn set_irc_rows(rows: Vec<ChatLine>) {
    let mut held = lock();
    if held.1 != rows {
        *held = (held.0 + 1, rows);
    }
}

/// The rows the IRC tab paints, oldest first.
pub fn irc_rows() -> Vec<ChatLine> {
    lock().1.clone()
}

/// [`irc_rows`] with the version of that list.
pub(crate) fn versioned_rows() -> (u64, Vec<ChatLine>) {
    lock().clone()
}

/// Whether the list holds a message.
pub(crate) fn has_messages() -> bool {
    lock().1.iter().any(|row| row.irc.is_some())
}

fn lock() -> MutexGuard<'static, (u64, Vec<ChatLine>)> {
    ROWS.lock().unwrap_or_else(PoisonError::into_inner)
}
