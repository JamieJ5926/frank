use std::io::{BufRead, BufReader, ErrorKind};
use std::path::Path;

use anyhow::Context;
use chrono::NaiveDateTime;

/// The daemon's reload times, read from `<daemon_dir>/daemon.log*`: each exit line whose reason
/// starts with `new binary installed`, stamped by its first 19 characters as UTC. Sorted, no
/// repeats.
pub(super) fn reload_times(daemon_dir: &Path) -> anyhow::Result<Vec<i64>> {
    let entries = match std::fs::read_dir(daemon_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", daemon_dir.display()));
        }
    };
    let mut times = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if !name.starts_with("daemon.log") || name.ends_with(".lock") {
            continue;
        }
        // Decoding per line equals decoding the whole file: b'\n' never sits inside a UTF-8 sequence.
        let mut reader = BufReader::new(std::fs::File::open(&path)?);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            let bytes = match buf.strip_suffix(b"\n") {
                Some(rest) => rest.strip_suffix(b"\r").unwrap_or(rest),
                None => buf.as_slice(),
            };
            let decoded = String::from_utf8_lossy(bytes);
            let line: &str = &decoded;
            let reason = line
                .split_once("exiting: pid ")
                .and_then(|(_, rest)| rest.split_once(": "))
                .map(|(_, reason)| reason);
            if reason.is_some_and(|reason| reason.starts_with("new binary installed")) {
                let stamp = line.get(..19).unwrap_or(line);
                let when = NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S")
                    .with_context(|| format!("reload time in {}: {line}", path.display()))?;
                times.push(when.and_utc().timestamp_millis());
            }
        }
    }
    times.sort_unstable();
    times.dedup();
    Ok(times)
}
