//! Local wall-clock labels for chat message headers.

/// `HH:MM:SS` in local time for a unix-epoch millisecond stamp.
///
/// `None` for an unknown stamp (`None` or `0`) or one chrono cannot represent.
pub fn clock_label(ts_ms: Option<u64>) -> Option<String> {
    local_time(ts_ms?, "%H:%M:%S")
}

/// `HH:MM` in local time, `None` where `clock_label` is.
pub fn clock_minutes(ts_ms: u64) -> Option<String> {
    local_time(ts_ms, "%H:%M")
}

fn local_time(ts_ms: u64, format: &str) -> Option<String> {
    let ms = i64::try_from(ts_ms).ok().filter(|ms| *ms > 0)?;
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|at| at.with_timezone(&chrono::Local).format(format).to_string())
}
