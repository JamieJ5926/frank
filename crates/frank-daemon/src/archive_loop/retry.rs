use std::path::Path;
use std::time::Duration;

use frank_archive::metrics::rollup::PruneReport;
use frank_archive::session_archive;
use frank_settings::metrics::MetricsSettings;

use super::{PrunePin, Setup, log_line};

/// Backoff between metrics prune retries on a locked database (an earlier issue): five retries after the
/// first attempt, so a lock held by another process is waited out across the retries instead of
/// failing the pass. Only a database-lock error is retried (see `is_database_lock`); every other
/// error returns at once.
const PRUNE_RETRY_DELAYS_SECS: [u64; 5] = [2, 5, 10, 20, 30];

/// The metrics prune and reclaim, or `None` when metrics are off or neither deleted a row nor freed
/// a page. `index_path` is the index file the daemon resolved; without it the child resolves its own.
/// A locked database (another process holds the write lock past the busy timeout) retries the whole
/// prune and reclaim with `PRUNE_RETRY_DELAYS_SECS` backoff, logging each retry to `daemon.log`; a retry reruns
/// the same prune, which is idempotent across a part-way stop (see
/// `frank_archive::metrics::rollup::prune`).
///
/// Each attempt's counts are accumulated before a retry, so the final line reports the whole pass:
/// a retry's fresh prune would otherwise lose the batches it already committed and the quarantine
/// copies it already removed in the attempt that hit the lock. A lock failure that exhausts the
/// retries returns its error instead of the accumulated counts, with the counts logged first, so
/// the caller's failure line stays visible however empty the totals are.
pub(super) fn prune_metrics(
    setup: &Setup,
    now_ms: i64,
    index_path: Option<&Path>,
    prune: Option<PrunePin>,
) -> anyhow::Result<Option<String>> {
    let metrics = setup.loaded.settings.get::<MetricsSettings>();
    let prune = prune.unwrap_or_else(|| PrunePin::of(&metrics));
    if !prune.enabled {
        return Ok(None);
    }
    let mut retries = 0;
    let mut total = PrunedTotals::default();
    loop {
        match prune_once(setup, now_ms, index_path, prune, &metrics) {
            Ok(done) => {
                total.add(done);
                return Ok(total.line());
            }
            Err(mut error) if is_database_lock(&error.error) => match error.partial.take() {
                Some(partial) => {
                    total.add(partial);
                    if retries >= PRUNE_RETRY_DELAYS_SECS.len() {
                        // Retries exhausted: the failure must stay visible. Returning the counts
                        // as a success would bypass the caller's `metrics prune: failed` line, and
                        // empty totals would emit no summary at all. Log the committed counts,
                        // then fail.
                        if let Some(line) = total.line() {
                            log_line(&format!(
                                "frank-daemon: session archive: metrics prune: {line} before the final failure"
                            ));
                        }
                        return Err(error.error);
                    }
                    let delay = Duration::from_secs(PRUNE_RETRY_DELAYS_SECS[retries]);
                    retries += 1;
                    log_line(&format!(
                        "frank-daemon: session archive: metrics prune: database locked, retrying in {}s ({} of {}): {:#}",
                        delay.as_secs(),
                        retries,
                        PRUNE_RETRY_DELAYS_SECS.len(),
                        error.error
                    ));
                    std::thread::sleep(delay);
                }
                None if retries < PRUNE_RETRY_DELAYS_SECS.len() => {
                    let delay = Duration::from_secs(PRUNE_RETRY_DELAYS_SECS[retries]);
                    retries += 1;
                    log_line(&format!(
                        "frank-daemon: session archive: metrics prune: database locked, retrying in {}s ({} of {}): {:#}",
                        delay.as_secs(),
                        retries,
                        PRUNE_RETRY_DELAYS_SECS.len(),
                        error.error
                    ));
                    std::thread::sleep(delay);
                }
                None => return Err(error.error),
            },
            Err(error) => return Err(error.error),
        }
    }
}

/// Whether `error` is SQLite's database-locked / busy verdict, by its error code through the
/// archive's own classifier, so a message naming a locked path never counts as one.
fn is_database_lock(error: &anyhow::Error) -> bool {
    session_archive::LostCause::of_error(error) == Some(session_archive::LostCause::DatabaseLock)
}

/// A prune attempt's failure, carrying the counts the attempt had committed before it failed:
/// the quarantine copies the sweep already removed when the prune itself failed, and the full
/// prune report when only the reclaim failed. `prune_metrics` accumulates those counts across
/// its lock-only retries so the final line reports the whole pass.
struct PruneError {
    error: anyhow::Error,
    partial: Option<PruneDone>,
}

impl From<anyhow::Error> for PruneError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            partial: None,
        }
    }
}

/// What one prune attempt removed, before [`prune_metrics`] decides whether to retry or to log:
/// the prune report and the quarantine sweep it ran, and the pages the reclaim freed. An attempt
/// that stops on a database lock part way returns the counts it had already committed with the
/// error, so a retry adds to them instead of losing them (see [`prune_once`]). `pruned` is `None`
/// when the prune itself failed: `rollup::prune` returns no report on error, so the rows its
/// committed windows deleted are uncountable here — only the sweep is carried, underreported
/// rather than double-counted on the retry (whose pruned report then misses those rows too, the
/// cutoff never having been stored).
struct PruneDone {
    pruned: Option<PruneReport>,
    swept: (usize, u64),
    pages_freed: u64,
}

/// The whole-pass totals `prune_metrics` reports: every attempt's removal counts summed, the
/// longest single write-lock hold kept as the maximum rather than a sum, and the byte-cap state
/// (`capped`, `cap_stop`, `file_bytes`) taken from the last attempt, so the line reports the file
/// the final attempt left, not the file an earlier attempt stopped at. `quota_copy_stop` keeps the
/// last non-empty reason: a retry after a stored cutoff skips the retention deletes, so its empty
/// value does not mean the rows were copied.
#[derive(Default)]
struct PrunedTotals {
    pruned: PruneReport,
    swept_files: usize,
    swept_bytes: u64,
    pages_freed: u64,
}

impl PrunedTotals {
    fn add(&mut self, done: PruneDone) {
        let Some(other) = done.pruned else {
            self.swept_files += done.swept.0;
            self.swept_bytes += done.swept.1;
            self.pages_freed += done.pages_freed;
            return;
        };
        self.pruned.calls += other.calls;
        self.pruned.tool_calls += other.tool_calls;
        self.pruned.rollup_rows += other.rollup_rows;
        self.pruned.events += other.events;
        self.pruned.prompt_blocks += other.prompt_blocks;
        self.pruned.pending_calls += other.pending_calls;
        self.pruned.quota_snapshots += other.quota_snapshots;
        self.pruned.batches += other.batches;
        self.pruned.longest_hold_ms = self.pruned.longest_hold_ms.max(other.longest_hold_ms);
        self.pruned.capped = other.capped;
        self.pruned.cap_cutoff_ms = other.cap_cutoff_ms;
        self.pruned.ledger_cap_cutoff_ms = other.ledger_cap_cutoff_ms;
        self.pruned.file_bytes = other.file_bytes;
        self.pruned.cap_stop = other.cap_stop;
        if !other.quota_copy_stop.is_empty() {
            self.pruned.quota_copy_stop = other.quota_copy_stop;
        }
        self.swept_files += done.swept.0;
        self.swept_bytes += done.swept.1;
        self.pages_freed += done.pages_freed;
    }

    /// The log line over the accumulated totals, or `None` when the pass deleted nothing, freed
    /// nothing, did not stop over the byte cap and had no failed quota copy, as one quiet attempt
    /// did.
    fn line(&self) -> Option<String> {
        let total = &self.pruned;
        let deleted = total.calls
            + total.tool_calls
            + total.rollup_rows
            + total.events
            + total.prompt_blocks
            + total.pending_calls
            + total.quota_snapshots;
        let over_cap = !total.cap_stop.is_empty();
        let copy_failed = !total.quota_copy_stop.is_empty();
        if deleted == 0
            && self.pages_freed == 0
            && self.swept_files == 0
            && !over_cap
            && !copy_failed
        {
            return None;
        }
        let mut line = format!(
            "metrics: pruned {} calls in {} batches, longest write lock {} ms, shrank {} pages",
            total.calls, total.batches, total.longest_hold_ms, self.pages_freed
        );
        if self.swept_files > 0 {
            line.push_str(&format!(
                "; removed quarantine copies: {} ({} bytes)",
                self.swept_files, self.swept_bytes
            ));
        }
        if total.capped {
            line.push_str(&format!(
                "; maxDbBytes cap: file now {} bytes",
                total.file_bytes
            ));
        }
        if over_cap {
            line.push_str(&format!(
                "; maxDbBytes cap stopped: {}; file now {} bytes",
                total.cap_stop, total.file_bytes
            ));
        }
        if copy_failed {
            line.push_str(&format!(
                "; old account quota snapshots were kept, because copying them to the history file failed: {}",
                total.quota_copy_stop
            ));
        }
        Some(line)
    }
}

/// One metrics prune attempt: open the index, sweep quarantine copies, prune past the retention
/// cutoff and under the byte cap, then reclaim free pages. The busy timeout is the pinned
/// `metrics.busyTimeoutMs` raised to at least 30 s, so the open itself waits out a lock another
/// process releases in that window; `prune_metrics` retries what still surfaces as locked.
///
/// A database-lock error after the sweep has run carries that attempt's committed counts with it
/// (a [`PruneDone`] on the error): the quarantine copies the sweep removed are gone whatever the
/// prune then did, and a failed prune returns no report (`rollup::prune` yields one only on
/// success), so when the prune itself fails only the sweep is carried (`pruned: None`). When the
/// prune succeeded and only the reclaim failed, the full report rides along, because the rows it
/// names are already deleted and a retry cannot count them again. The lock-only retry
/// (the reclaim passes `full_rewrite = false`) is unchanged.
fn prune_once(
    setup: &Setup,
    now_ms: i64,
    index_path: Option<&Path>,
    prune: PrunePin,
    metrics: &MetricsSettings,
) -> anyhow::Result<PruneDone, PruneError> {
    let mut location = setup.index_location();
    if let Some(index_path) = index_path {
        // An absolute path resolves to itself, so `open` below reaches the same file as the daemon.
        // The pin is a `PathBuf` (the environment pin above), never a lossy string.
        location.metrics_db = Some(index_path.to_path_buf());
    }
    location.busy_timeout_ms = prune.busy_timeout_ms;
    location.busy_timeout_ms = location.busy_timeout_ms.max(30_000);
    let db_path = location.path()?;
    let frank_archive::index::Store { conn, .. } = location.open()?;
    // While the search tables remain, the byte cap is off: it must not delete ledger days to pay for their bytes.
    let max_db_bytes = if session_archive::hit_move::hit_present(&conn)? {
        0
    } else {
        prune.max_db_bytes
    };
    let swept = frank_archive::index::remove_quarantine_copies(&db_path)?;
    let pruned = frank_archive::metrics::rollup::prune(
        &conn,
        prune.retention_days,
        now_ms,
        metrics.prune_batch_rows,
        max_db_bytes,
    )
    .map_err(|error| PruneError {
        error,
        partial: Some(PruneDone {
            pruned: None,
            swept,
            pages_freed: 0,
        }),
    })?;
    let reclaimed = frank_archive::metrics::rollup::reclaim(
        &conn,
        metrics.vacuum_free_percent,
        metrics.prune_batch_rows,
        false,
    )
    .map_err(|error| PruneError {
        error,
        partial: Some(PruneDone {
            pruned: Some(pruned.clone()),
            swept,
            pages_freed: 0,
        }),
    })?;
    Ok(PruneDone {
        pruned: Some(pruned),
        swept,
        pages_freed: reclaimed.pages_freed,
    })
}
