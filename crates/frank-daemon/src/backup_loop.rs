//! The daemon's rolling copy of the session archive. `backup.sessionsSecs` seconds apart, a thread
//! of its own copies `sessions.sqlite` to one zstd copy `sessions.sqlite.bak.zst` beside it, so a damaged archive has
//! a recent copy to fall back on. A copy of another database than the present one, which was then made anew after a loss,
//! is kept under a second name first. With no archive yet it looks again after `RETRY` instead; a copy that
//! fails waits `RETRY`, then twice as long each time, up to the interval. `frank-archive::backup` owns the
//! SQLite copy and its file placement; this thread only keeps the timer.
//! Owners: frank-daemon::backup_loop, frank-archive::backup.

use std::sync::Arc;
use std::time::Duration;

use frank_archive::backup;
use frank_runtime::runtime::setup::Setup;
use frank_settings::backup::BackupSettings;

/// The wait before looking again when no copy was made. On a new install the archive child writes the
/// database just after this thread first looks, so a full interval would leave a day with no copy. It
/// is also the first wait after a failed copy, which doubles from there: a copy that keeps failing, as
/// on a nearly full disk, writes the whole database each try.
const RETRY: Duration = Duration::from_secs(backup::SESSIONS_RETRY_SECS);

/// Start the timer, or do nothing when `backup.sessionsSecs` is `0`. The copy is checked at start,
/// not on a fresh interval, so a daemon restarted more often than the interval still copies.
pub fn start(setup: Arc<Setup>) {
    let cfg = setup.loaded.settings.get::<BackupSettings>().clone();
    if cfg.sessions_secs == 0 {
        return;
    }
    let every = Duration::from_secs(cfg.sessions_secs);
    let options = match backup::SqliteCopyOptions::from_settings(&cfg) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("frank-daemon: session backup: {error:#}");
            return;
        }
    };
    let thread = std::thread::Builder::new()
        .name("frank-session-backup".to_owned())
        .spawn(move || {
            let (src, dst) = match backup::sessions_paths(&setup.agent_dir, &setup.loaded.settings)
            {
                Ok(paths) => paths,
                Err(error) => {
                    eprintln!("frank-daemon: session backup: no archive path: {error:#}");
                    return;
                }
            };
            // The last line logged for a missed copy, so that a retry says it again only when it changes.
            let mut told = String::new();
            // The wait after the next failed copy.
            let mut backoff = RETRY;
            loop {
                let (missed, wait) = match backup::due_in(&dst, every) {
                    Ok(wait) if wait > Duration::ZERO => {
                        std::thread::sleep(wait);
                        continue;
                    }
                    Ok(_) => match backup::refresh_sqlite(&src, &dst, &options) {
                        Ok(Some(refreshed)) => {
                            if let Some(kept) = refreshed.kept {
                                eprintln!(
                                    "frank-daemon: session backup: {} is not a later state of the database in the last copy, so that copy is kept as {} and nothing removes it by itself; `frank sessions restore --from {}` brings it back",
                                    src.display(),
                                    kept.display(),
                                    kept.display()
                                );
                            }
                            eprintln!(
                                "frank-daemon: session backup: copied {} to {}",
                                src.display(),
                                dst.display()
                            );
                            told.clear();
                            backoff = RETRY;
                            std::thread::sleep(every);
                            continue;
                        }
                        Ok(None) => {
                            backoff = RETRY;
                            (format!("no archive yet at {}", src.display()), RETRY)
                        }
                        Err(error) => {
                            let wait = backoff;
                            backoff = backoff.saturating_mul(2).min(every);
                            (format!("failed: {error:#}"), wait)
                        }
                    },
                    Err(error) => (format!("{error:#}"), RETRY),
                };
                if missed != told {
                    eprintln!("frank-daemon: session backup: {missed}");
                    told = missed;
                }
                std::thread::sleep(wait.min(every));
            }
        });
    if let Err(error) = thread {
        eprintln!("frank-daemon: no thread to run the session backup: {error}");
    }
}
