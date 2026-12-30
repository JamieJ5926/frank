//! Per-connection memo for the rollup generation check. `generation_is_current` is a pure function
//! of the rollup contents and `structure_revision`, so once it passes on one connection it stays
//! current there until another connection writes or the file is replaced. The cache is keyed by
//! connection handle, path and file identity, and invalidated when `schema_version` or
//! `data_version` moves: own-connection writes move neither, another writer's move `data_version`.
//!
//! The numeric handle alone is not a connection identity: SQLite may reuse it for a new connection
//! after the old one closes, and a `:memory:` database has no path or file identity at all. A cache
//! hit therefore also requires a TEMP marker row (`frank_rollup_ready`) on this connection holding
//! the structure revision that was proven. TEMP schema dies with its connection, so a reused handle
//! on a new connection misses until that connection proves generation itself.
//!
//! Only a successful `ensure_generation_uncached` publishes (marker row plus cache entry), and only
//! outside a transaction: a transaction that rolls back would leave the marker claiming a proof
//! whose rebuild never landed. Publishing is also race-checked — the version pragmas are captured
//! before the uncached check and recaptured after, and the entry is published only when they match,
//! so a foreign write landing during the check leaves this connection cold for the next call.
//! `generation_current` never publishes: it runs no `migrate_columns`, so a true answer there does
//! not prove the table shape an `ensure_generation` would.
//!
//! The probe counter increments once per actual uncached generation check (an
//! `ensure_generation_uncached` run or a `generation_is_current` run). The marker SELECT and the
//! pragma reads that validate a hit are validation, not counted.
//!
//! A memo hit is not trusted outright: own-connection writes move neither version pragma, so a
//! same-connection `DELETE FROM rollup` (or worse) would leave a stale memo claiming current.
//! `guard_current` therefore re-checks the generation on every hit, running the same three
//! indexed seeks as `generation_is_current` (no row below or above the current revision, a
//! current row present, else no call rows) — counted as one guard check, never as a probe —
//! and a failed guard falls through to the full uncached check. The guard matches the full
//! check exactly, so making it weaker (an equality seek alone) would let a mixed-revision
//! rollup — a current row alongside stale ones — pass here while the full check rebuilds.

use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::Connection;

use super::{ensure_generation_uncached, generation_is_current, structure_revision};

/// Actual (uncached) generation checks run since the last reset.
static GENERATION_PROBES: AtomicU64 = AtomicU64::new(0);

pub fn generation_probes() -> u64 {
    GENERATION_PROBES.load(Ordering::Relaxed)
}

pub fn reset_generation_probes() {
    GENERATION_PROBES.store(0, Ordering::Relaxed);
}

/// Same-connection guard runs: one per memo hit re-validated.
static GUARD_CHECKS: AtomicU64 = AtomicU64::new(0);

pub fn guard_checks() -> u64 {
    GUARD_CHECKS.load(Ordering::Relaxed)
}

struct Entry {
    handle: usize,
    path: Option<String>,
    file_id: Option<(u64, u64)>,
    schema_version: i64,
    data_version: i64,
}

static READY: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

fn handle_of(conn: &Connection) -> usize {
    // The sqlite3 pointer identifies the connection for its lifetime; a reused pointer for a new
    // connection is still guarded by path, file identity, both version pragmas and the TEMP marker.
    (unsafe { conn.handle() }) as usize
}

fn path_of(conn: &Connection) -> Option<String> {
    conn.path()
        .filter(|path| !path.is_empty() && *path != ":memory:")
        .map(str::to_owned)
}

fn file_id_of(path: Option<&str>) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path?).ok()?;
    Some((meta.dev(), meta.ino()))
}

fn versions(conn: &Connection) -> rusqlite::Result<(i64, i64)> {
    Ok((
        conn.query_row("PRAGMA schema_version", [], |row| row.get(0))?,
        conn.query_row("PRAGMA data_version", [], |row| row.get(0))?,
    ))
}

fn current_entry(conn: &Connection) -> Option<Entry> {
    let (schema_version, data_version) = versions(conn).ok()?;
    let path = path_of(conn);
    Some(Entry {
        handle: handle_of(conn),
        file_id: file_id_of(path.as_deref()),
        path,
        schema_version,
        data_version,
    })
}

/// Whether this connection carries the TEMP marker `publish` left for the proven revision.
/// Validation only: this SELECT is not a generation probe.
fn marker_present(conn: &Connection) -> bool {
    let rev: Option<i64> = match conn.query_row(
        "SELECT rev FROM temp.frank_rollup_ready",
        [],
        |row| row.get(0),
    ) {
        Ok(rev) => rev,
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(_) => return false,
    };
    rev == Some(structure_revision())
}

/// Whether this connection was proven current and nothing it can see has changed since. A hit
/// inside a transaction is allowed (it answers without probing); publishing from one is not.
pub fn is_ready(conn: &Connection) -> bool {
    if !marker_present(conn) {
        return false;
    }
    let Some(now) = current_entry(conn) else {
        return false;
    };
    let Ok(ready) = READY.lock() else {
        return false;
    };
    ready.iter().any(|entry| {
        entry.handle == now.handle
            && entry.path == now.path
            && entry.file_id == now.file_id
            && entry.schema_version == now.schema_version
            && entry.data_version == now.data_version
    })
}

fn mark_ready(conn: &Connection, before_versions: (i64, i64)) {
    let path = path_of(conn);
    let entry = Entry {
        handle: handle_of(conn),
        file_id: file_id_of(path.as_deref()),
        path,
        schema_version: before_versions.0,
        data_version: before_versions.1,
    };
    let Ok(mut ready) = READY.lock() else {
        return;
    };
    ready.retain(|existing| existing.handle != entry.handle);
    ready.push(entry);
    if ready.len() > 64 {
        let excess = ready.len() - 64;
        ready.drain(0..excess);
    }
}

/// Leaves the TEMP marker and the cache entry for a generation just proven. Only called outside a
/// transaction, after the before/after pragmas matched. A failure here only means the next call
/// probes again, so it is not propagated.
fn publish(conn: &Connection, before_versions: (i64, i64)) {
    let published = (|| -> rusqlite::Result<()> {
        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS frank_rollup_ready(rev INTEGER)",
        )?;
        conn.execute("DELETE FROM temp.frank_rollup_ready", [])?;
        conn.execute(
            "INSERT INTO temp.frank_rollup_ready(rev) VALUES (?1)",
            [structure_revision()],
        )?;
        Ok(())
    })();
    if published.is_ok() {
        mark_ready(conn, before_versions);
    }
}

/// Same-connection re-validation of a memo hit: the same three seeks `generation_is_current`
/// runs — no rollup row below or above the current revision, a current-revision row present,
/// else no call rows to roll up. Mirrored exactly, not weakened: an equality seek alone passes
/// a mixed-revision rollup the full check would rebuild. A missing rollup table (or any error)
/// is not current. Counted once in `GUARD_CHECKS`, never in `GENERATION_PROBES`: the full
/// uncached check that a failed guard falls through to is what `GENERATION_PROBES` counts.
fn guard_current(conn: &Connection) -> bool {
    GUARD_CHECKS.fetch_add(1, Ordering::Relaxed);
    let revision = structure_revision();
    let has_other = |sql: &'static str| {
        conn.prepare_cached(sql)
            .and_then(|mut stmt| stmt.exists([revision]))
    };
    match (has_other("SELECT 1 FROM rollup WHERE structure_revision < ?1 LIMIT 1"), has_other("SELECT 1 FROM rollup WHERE structure_revision > ?1 LIMIT 1")) {
        (Ok(false), Ok(false)) => {}
        _ => return false,
    }
    match has_other("SELECT 1 FROM rollup WHERE structure_revision = ?1 LIMIT 1") {
        Ok(true) => true,
        Ok(false) => conn
            .prepare_cached("SELECT 1 FROM call LIMIT 1")
            .and_then(|mut stmt| stmt.exists([]))
            .map(|has_call| !has_call)
            .unwrap_or(false),
        Err(_) => false,
    }
}

pub fn ensure_generation(conn: &Connection) -> anyhow::Result<()> {
    if is_ready(conn) && guard_current(conn) {
        return Ok(());
    }
    // Captured before the uncached check and recaptured after: a foreign write landing during
    // the check moves a version, and then nothing is published.
    let before = versions(conn).ok();
    GENERATION_PROBES.fetch_add(1, Ordering::Relaxed);
    ensure_generation_uncached(conn)?;
    // Never publish from inside a transaction: its rollback would strand the marker.
    if conn.is_autocommit() {
        if let Some(before_versions) = before {
            if Some(before_versions) == versions(conn).ok() {
                publish(conn, before_versions);
            }
        }
    }
    Ok(())
}

pub fn generation_current(conn: &Connection) -> anyhow::Result<bool> {
    if is_ready(conn) && guard_current(conn) {
        return Ok(true);
    }
    // Never publishes, in or out of a transaction: this probe runs no `migrate_columns`, so only
    // a successful `ensure_generation_uncached` may mark the connection ready.
    GENERATION_PROBES.fetch_add(1, Ordering::Relaxed);
    Ok(generation_is_current(conn)?)
}
