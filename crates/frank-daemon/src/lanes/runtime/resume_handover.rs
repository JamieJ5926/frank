//! The handover list: the file a handover writes for the next start to read back, and the reader that takes it.

use std::fs;
use std::io::ErrorKind;
use std::ops::RangeInclusive;
use std::path::Path;
use std::time::UNIX_EPOCH;

use frank_fs::durable_write::durable_write;

/// The file in the daemon directory that names the lanes a handover hands to the next start, one id
/// per line.
pub(super) const HANDOVER_LANES: &str = "handover-lanes";

/// Starts the line of the list that holds when the daemon that wrote it started, in Unix
/// milliseconds. A daemon from before this line reads it as a lane id that no row has.
const STARTED: &str = "daemon-started-ms ";

/// Add this daemon's start to the list it just wrote in `dir`, once. A write that fails leaves the
/// list as it was, which costs the cut calls their duration only.
pub(super) fn stamp_started(dir: &Path, started_ms: u64) {
    let path = dir.join(HANDOVER_LANES);
    let stamped = fs::read_to_string(&path)
        .map_err(anyhow::Error::from)
        .and_then(|mut text| {
            if text.lines().any(|line| line.starts_with(STARTED)) {
                return Ok(());
            }
            text.push_str(&format!("{STARTED}{started_ms}\n"));
            durable_write(&path, text.as_bytes())
        });
    if let Err(error) = stamped {
        eprintln!("frank-daemon: the handover list has no daemon start time: {error:#}");
    }
}

/// When the daemon that left the list in `dir` was running, in Unix milliseconds: from its start to
/// its write of the list. `None` when it left no list, so it died without handing over, or a list
/// with no start time. Read before `take_handover` deletes the file.
pub(super) fn previous_ran(dir: &Path) -> Option<RangeInclusive<u64>> {
    let path = dir.join(HANDOVER_LANES);
    let text = fs::read_to_string(&path).ok()?;
    let started = text
        .lines()
        .find_map(|line| line.strip_prefix(STARTED))?
        .parse()
        .ok()?;
    let written = fs::metadata(&path).and_then(|meta| meta.modified()).ok()?;
    let written = u64::try_from(written.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()?;
    Some(started..=written)
}

/// Read the lane ids a handover left in `dir`, then delete the file. No file at all means the
/// previous daemon died without handing over, so the caller gets `None` and the restart resumes the
/// shallowest `daemon.restartResumeMax` `Running` rows. A file that cannot be deleted resumes nothing: a start that read it again would resume the
/// same lanes a second time.
pub(super) fn take_handover(dir: &Path) -> Option<Vec<String>> {
    let path = dir.join(HANDOVER_LANES);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return None,
        Err(err) => {
            eprintln!("frank-daemon: cannot read {}: {err}", path.display());
            return Some(Vec::new());
        }
    };
    if let Err(err) = fs::remove_file(&path) {
        eprintln!(
            "frank-daemon: cannot remove {}, so no lane is resumed: {err}",
            path.display()
        );
        return Some(Vec::new());
    }
    Some(
        text.lines()
            .filter(|line| !line.is_empty() && !line.starts_with(STARTED))
            .map(str::to_owned)
            .collect(),
    )
}
