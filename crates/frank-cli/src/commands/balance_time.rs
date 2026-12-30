//! `frank balance` time helpers: the `--for` duration parser and the wall-clock seconds the
//! balance state is stamped with. Moved out of balance.rs to keep that file under its size limit.
use std::time::{SystemTime, UNIX_EPOCH};

/// Parses `--for` into seconds: `Nh` hours or `Nm` minutes, and nothing else.
pub(super) fn for_secs(text: &str) -> Result<u64, String> {
    let invalid = || {
        format!(
            "invalid --for duration '{text}': expected Nh hours or Nm minutes, such as 2h or 30m"
        )
    };
    let (count, multiplier) = if let Some(count) = text.strip_suffix('h') {
        (count, 3600u64)
    } else if let Some(count) = text.strip_suffix('m') {
        (count, 60u64)
    } else {
        return Err(invalid());
    };
    let count: u64 = count.parse().map_err(|_| invalid())?;
    if count == 0 {
        return Err(invalid());
    }
    count
        .checked_mul(multiplier)
        .ok_or_else(|| format!("--for duration '{text}' is too large"))
}

pub(super) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}
