//! Deadline and clock text for the Inbox tab's time cells.

use chrono::{DateTime, Local};

/// Time left to the deadline: `due` with no deadline or once it has passed, `m:ss` under an hour,
/// `XXhYY` under two days, else `Nd`.
pub fn countdown(decide_by_ms: u64, now_ms: u64) -> String {
    let Some(left_ms) = decide_by_ms.checked_sub(now_ms).filter(|ms| *ms > 0) else {
        return "due".to_owned();
    };
    let secs = left_ms / 1000;
    if left_ms < 3_600_000 {
        format!("{}:{:02}", secs / 60, secs % 60)
    } else if left_ms < 2 * 86_400_000 {
        format!("{}h{:02}", secs / 3600, secs % 3600 / 60)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// True while the deadline is more than zero and less than ten minutes away.
pub fn time_hot(decide_by_ms: u64, now_ms: u64) -> bool {
    decide_by_ms
        .checked_sub(now_ms)
        .is_some_and(|left_ms| left_ms > 0 && left_ms < 600_000)
}

/// Local `HH:MM` of a unix-millisecond stamp; empty when chrono cannot represent it.
pub fn clock(ms: u64) -> String {
    local_time(ms, "%H:%M")
}

/// Local `HH:MM:SS` of a unix-millisecond stamp; empty when chrono cannot represent it.
pub fn clock_secs(ms: u64) -> String {
    local_time(ms, "%H:%M:%S")
}

fn local_time(ms: u64, format: &str) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .map_or_else(String::new, |at| {
            at.with_timezone(&Local).format(format).to_string()
        })
}
