//! The wall clock: the one place a reading of it becomes epoch milliseconds and UTC text, and that
//! text becomes a clock time to show.
//!
//! One overflow rule holds for every caller. A clock reading before 1970 is 0 milliseconds, and
//! `None` from [`since_epoch`] for the one caller that must not invent a time, because a token
//! expiry of 0 reads as 1970 and would call every stored token expired. A reading past the
//! largest `u64` millisecond count saturates instead of wrapping.
//!
//! Source: old Frank `packages/session/src/sessions.rs` `Date.now()` millisecond clock and
//! `session/store.rs` `now_iso8601` (`Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)`),
//! lifted unchanged so the timestamps already on disk keep their exact shape.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local, SecondsFormat, Utc};

/// How far `time` sits from the Unix epoch, `None` when the clock reads before 1970.
pub fn since_epoch(time: SystemTime) -> Option<Duration> {
    time.duration_since(UNIX_EPOCH).ok()
}

/// The wall clock as milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    since_epoch(SystemTime::now()).map_or(0, |span| {
        u64::try_from(span.as_millis()).unwrap_or(u64::MAX)
    })
}

/// The wall clock as UTC text, `2026-10-30T09:41:07.412Z`.
pub fn now_iso8601() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The RFC 3339 `stamp` as `HH:MM`, on the machine's local clock when `local`, else in UTC.
pub fn hm_in_zone(stamp: &str, local: bool) -> Option<String> {
    let at = DateTime::parse_from_rfc3339(stamp).ok()?;
    Some(if local {
        at.with_timezone(&Local).format("%H:%M").to_string()
    } else {
        at.with_timezone(&Utc).format("%H:%M").to_string()
    })
}
