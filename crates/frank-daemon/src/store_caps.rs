//! The session store's caps. A thread of its own runs the transcript sweep every
//! `sessions.compressIntervalSecs` seconds: a transcript `sessions.compressAfterDays` old (or a
//! store over `sessions.maxBytesGb`) is rewritten as `.jsonl.zst`, and the search still reads it.
//! `frank-session::session::store_caps` stays the one owner of what a sweep writes.
//!
//! The sqlite reclaim is not part of that pass. It runs once a `sessions.prune` has removed rows,
//! through `prune_sessions_db`, which the `SessionsPrune` wire op calls.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use frank_archive::backup;
use frank_archive::metrics::rollup;
use frank_archive::session_archive;
use frank_runtime::runtime::setup::Setup;
use frank_session::session::store_caps::{self, CompressPolicy};
use frank_settings::backup::BackupSettings;
use frank_settings::session_search::SessionSearchSettings;
use frank_settings::sessions::SessionsSettings;
use frank_settings::Settings;

/// Start the interval, or do nothing when `sessions.compressIntervalSecs` is `0`. The first pass
/// runs as soon as the thread starts; later passes are `sessions.compressIntervalSecs` apart.
pub fn start(setup: Arc<Setup>) {
    let secs = setup
        .global_only
        .settings
        .get::<SessionsSettings>()
        .compress_interval_secs;
    if secs == 0 {
        return;
    }
    let thread = std::thread::Builder::new()
        .name("frank-store-caps".to_owned())
        .spawn(move || {
            loop {
                eprintln!("frank-daemon: store caps: {}", pass(&setup));
                std::thread::sleep(Duration::from_secs(secs));
            }
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to run the store caps: {error}");
    }
}

/// One transcript sweep.
fn pass(setup: &Setup) -> String {
    let sessions = setup.global_only.settings.get::<SessionsSettings>();
    let policy = CompressPolicy {
        after_days: sessions.compress_after_days,
        max_bytes_gb: sessions.max_bytes_gb,
        min_idle_secs: sessions.compress_min_idle_secs,
    };
    let root = match setup.sessions_root(None) {
        Err(error) => return format!("failed: {error:#}"),
        Ok(root) => root,
    };
    match store_caps::sweep(&root, &policy, frank_types::now_ms()) {
        Err(error) => format!("failed: {error:#}"),
        Ok(report) => format!(
            "compressed {}, skipped busy {}, failed {} ({:?}), bytes {} -> {} (total {})",
            report.compressed,
            report.skipped_busy,
            report.failed,
            report.first_error,
            report.bytes_before,
            report.bytes_after,
            report.total_bytes
        ),
    }
}

/// The `SessionsPrune` reclaim: after rows were removed, returns the freed pages of the session
/// archive to the filesystem. Returns `skipped` when `sessions.vacuumAfterPrune` is off and
/// `absent` when the archive file does not exist. Returns `refused: <why>`, with no file changed,
/// when the archive's rolling copy is missing, empty, older than twice `backup.sessionsSecs`, or
/// turned off. The first call on a file still in the default
/// mode converts it to incremental and rewrites it (`VACUUM` holds the write lock for the copy);
/// later calls step the freelist back `sessions.vacuumStepPages` at a time. With
/// `sessions.incrementalVacuum` off, a file already in incremental mode is left alone.
pub fn prune_sessions_db(agent_dir: &Path, settings: &Settings) -> Result<String> {
    let sessions = settings.get::<SessionsSettings>();
    if !sessions.vacuum_after_prune {
        return Ok("skipped".to_owned());
    }
    let search = settings.get::<SessionSearchSettings>();
    let path = session_archive::archive_path(agent_dir, search.archive_path.as_deref())?;
    if !path.exists() {
        return Ok("absent".to_owned());
    }
    // Before the open, which can already write to the archive.
    let backup_secs = settings.get::<BackupSettings>().sessions_secs;
    let max_age = Duration::from_secs(backup_secs.saturating_mul(2));
    if let Err(error) = backup::require_fresh(&path, max_age) {
        return Ok(format!("refused: {error:#}"));
    }
    let conn = session_archive::open(&path, search.archive_busy_timeout_ms)?;
    if !sessions.incremental_vacuum {
        let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        if mode == 2 {
            return Ok("skipped: incrementalVacuum is off".to_owned());
        }
    }
    let mut wal = path.clone().into_os_string();
    wal.push("-wal");
    let wal = Path::new(&wal);
    let (file_before, wal_before) = (file_bytes(&path), file_bytes(wal));
    let reclaimed = rollup::reclaim(&conn, 1, sessions.vacuum_step_pages, true);
    // `VACUUM` leaves the whole rewrite in the log, and the main file shrinks only at a checkpoint.
    session_archive::truncate_wal(&conn);
    let reclaimed = reclaimed?;
    Ok(format!(
        "converted {}, freed {} pages, file {file_before} -> {} bytes, wal {wal_before} -> {} bytes",
        reclaimed.converted,
        reclaimed.pages_freed,
        file_bytes(&path),
        file_bytes(wal)
    ))
}

/// The size of `path` for the reclaim report; a missing log counts as 0.
fn file_bytes(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}
