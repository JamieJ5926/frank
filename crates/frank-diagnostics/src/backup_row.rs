//! The `sessions_backup` row of `frank doctor`: how old the daemon's rolling copy of the session
//! archive is. `frank-daemon::backup_loop` writes the copy every `backup.sessionsSecs`; this row
//! fails when that copy is missing, empty or two intervals old, so a stopped backup is seen. An
//! archive just created may still lack its first copy. It only reads file metadata.

use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, SystemTime};

use frank_archive::backup::{SESSIONS_RETRY_SECS, sessions_paths};
use frank_fmt::truncate::format_size;
use frank_runtime::runtime::setup::Setup;
use frank_settings::backup::BackupSettings;

use crate::doctor::Check;

const NAME: &str = "sessions_backup";
/// How long after the archive is created its first copy may still be missing: three of the backup
/// loop's retries.
const FIRST_COPY_GRACE: Duration = Duration::from_secs(SESSIONS_RETRY_SECS * 3);
/// A plain reload is a no-op on an unchanged build, so the fix forces it: the backup timer starts with
/// the daemon and copies at once when the copy is due.
const FIX: &str = "read the `session backup:` lines in daemon.log, then run frank daemon reload --force (frank daemon start when it is down): the daemon makes a due copy as it starts; backup.sessionsSecs sets the interval, 0 turns copies off";

/// Reads the same settings layer as the daemon's backup loop.
pub(crate) fn check(setup: &Setup) -> Check {
    let settings = &setup.loaded.settings;
    match sessions_paths(&setup.agent_dir, settings) {
        Ok((archive, copy)) => judge(
            &archive,
            &copy,
            settings.get::<BackupSettings>().sessions_secs,
        ),
        Err(error) => Check::fail(
            NAME,
            format!("no archive path: {error:#}"),
            "correct sessionSearch.archivePath in the global settings file",
        ),
    }
}

/// The row for the copy `copy` of `archive`, due every `every_secs` seconds.
fn judge(archive: &Path, copy: &Path, every_secs: u64) -> Check {
    if every_secs == 0 {
        return Check::pass(
            NAME,
            format!(
                "warning: copies of {} are off; set backup.sessionsSecs above 0 to turn them on",
                archive.display()
            ),
        );
    }
    let live = match stat(archive) {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            return Check::pass(NAME, format!("no archive yet at {}", archive.display()));
        }
        Err(error) => return unreadable(NAME, archive, &error),
    };
    // The archive's age is its file's creation time: every write moves the modification time, and a
    // restore cannot set the creation time back or forward, so a replaced file gets one grace only.
    // Where the filesystem records none, there is no grace.
    let created = live
        .created()
        .ok()
        .and_then(|created| SystemTime::now().duration_since(created).ok());
    let live = format!("live file changed {} ago", age_text(age(&live)));
    let limit = Duration::from_secs(every_secs.saturating_mul(2));
    let meta = match stat(copy) {
        Ok(Some(meta)) => meta,
        Ok(None) => {
            return match created {
                Some(since) if since < FIRST_COPY_GRACE.min(limit) => Check::pass(
                    NAME,
                    format!(
                        "first copy is due: {} is not written yet, archive created {} ago",
                        copy.display(),
                        age_text(since)
                    ),
                ),
                _ => Check::fail(NAME, format!("{} is missing, {live}", copy.display()), FIX),
            };
        }
        Err(error) => return unreadable(NAME, copy, &error),
    };
    let old = age(&meta);
    let size = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    let detail = format!(
        "{} {}, {} old (limit {}), {live}",
        copy.display(),
        format_size(size),
        age_text(old),
        age_text(limit)
    );
    if size == 0 {
        Check::fail(
            NAME,
            format!("{detail}: the copy is empty"),
            format!("remove {}, then: {FIX}", copy.display()),
        )
    } else if old >= limit {
        Check::fail(NAME, format!("{detail}: the copy is stale"), FIX)
    } else {
        Check::pass(NAME, detail)
    }
}

/// The metadata of `path`, or `None` when nothing is there.
fn stat(path: &Path) -> std::io::Result<Option<Metadata>> {
    match fs::metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn unreadable(name: &'static str, path: &Path, error: &std::io::Error) -> Check {
    Check::fail(
        name,
        format!("{} did not read: {error}", path.display()),
        format!("make {} readable", path.display()),
    )
}

/// How long ago the file was written. A time in the future counts as now, as the backup loop's
/// `due_in` counts it.
fn age(meta: &Metadata) -> Duration {
    meta.modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .unwrap_or_default()
}

/// `Ns`, `Nm` or `Nh Nm`. Hours are not folded into days, so an age just past the limit reads as older.
pub(crate) fn age_text(age: Duration) -> String {
    let secs = age.as_secs();
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}
