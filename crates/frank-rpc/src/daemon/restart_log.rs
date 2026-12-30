//! The daemon's `restarts.tsv`: one row per daemon exit or start, appended beside `daemon.log`.
//!
//! A row is `time, why, old build, new build, turns cut[, detail]`, tab-separated. `detail` is the
//! caller column for `stop`, `signal` and `manual` rows and the panic/idle note for a `crash` row;
//! tabs and newlines become spaces here so no value can add a column or a row.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// The file beside `daemon.log` that holds the restart rows.
pub const RESTARTS_FILE: &str = "restarts.tsv";

/// The install throttle window in seconds from `INSTALL_VERIFY_MIN_INTERVAL_SECS`: unset, empty or
/// non-numeric is the 7200-second default `tools/install-verify.sh` uses; zero or negative disables
/// the throttle.
pub fn install_throttle_window_secs(value: Option<&str>) -> i64 {
    const DEFAULT: i64 = 7200;
    match value.map(str::trim) {
        None | Some("") => DEFAULT,
        Some(text) => text.parse::<i64>().unwrap_or(DEFAULT),
    }
}

/// Append one row to `restarts.tsv` in `dir`. An empty or missing `detail` writes the five-column
/// row. The open is non-blocking so a FIFO at the path fails at once instead of waiting for a reader.
pub fn append(
    dir: &Path,
    time: &str,
    why: &str,
    old: &str,
    new: &str,
    turns_cut: usize,
    detail: Option<&str>,
) -> io::Result<()> {
    let detail = detail.map(|detail| detail.replace(['\t', '\n', '\r'], " "));
    let row = match detail.as_deref() {
        Some(detail) if !detail.trim().is_empty() => {
            format!("{time}\t{why}\t{old}\t{new}\t{turns_cut}\t{detail}\n")
        }
        _ => format!("{time}\t{why}\t{old}\t{new}\t{turns_cut}\n"),
    };
    std::fs::create_dir_all(dir)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(dir.join(RESTARTS_FILE))?
        .write_all(row.as_bytes())
}
