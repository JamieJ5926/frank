//! Subscription quota windows and their snapshots in the metrics index. One window is one usage
//! window of one account, such as `five_hour`. Each poll records a snapshot of it, and the window
//! row says whether the account still has that window.

use frank_types::QuotaWindow;
use rusqlite::{Connection, params};

/// The newest snapshot of one reported (`active` or `exhausted`) window.
#[derive(Debug, Clone, PartialEq)]
pub struct LatestWindow {
    pub account_key: String,
    pub provider: String,
    pub window_id: String,
    pub used_percent: f64,
    pub cycle_end_ms: Option<i64>,
    pub observed_at_ms: i64,
}

/// Records one poll of an account's windows in one transaction. It marks the account's windows
/// inactive first, so a window the endpoint stopped reporting does not stay active with a stale
/// reading. Each reported window is marked `exhausted` when the account has a non-expired window at
/// 100% used or more, else `active`, and its reading is written under `observed_at_ms`; recording the
/// same observation again replaces it. A file database hands the poll to the index's writer thread,
/// which writes it with `write_windows`.
pub fn record(
    conn: &Connection,
    account_key: &str,
    provider: &str,
    windows: &[QuotaWindow],
    observed_at_ms: i64,
) -> anyhow::Result<()> {
    if let Some(path) = crate::index::record_path(conn) {
        let _ = crate::index::writer(&path).send(crate::index::Job::Quota {
            account_key: account_key.to_owned(),
            provider: provider.to_owned(),
            windows: windows.to_vec(),
            observed_at_ms,
        });
        return Ok(());
    }
    write_windows(conn, account_key, provider, windows, observed_at_ms)
}

/// Writes one poll's windows on `conn` in one transaction. Availability is `active` when no
/// non-expired reported window is at 100% used or more, `exhausted` when one is (a window past its
/// `cycle_end_ms` counts as reset), and `inactive` when the endpoint no longer reports the window.
/// The index's writer thread calls this.
pub fn write_windows(
    conn: &Connection,
    account_key: &str,
    provider: &str,
    windows: &[QuotaWindow],
    observed_at_ms: i64,
) -> anyhow::Result<()> {
    let account_exhausted = windows.iter().any(|window| {
        window.used_percent >= 100.0
            && window.resets_at_ms.map_or(true, |end| end > observed_at_ms)
    });
    let availability = if account_exhausted {
        "exhausted"
    } else {
        "active"
    };
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE account_quota_windows SET availability = 'inactive' \
         WHERE account_key = ?1 AND provider = ?2",
        params![account_key, provider],
    )?;
    for window in windows {
        tx.execute(
            "INSERT INTO account_quota_windows (account_key, provider, provider_window_id, availability) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(account_key, provider, provider_window_id) DO UPDATE SET availability = ?4",
            params![account_key, provider, window.id, availability],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO account_quota_snapshots \
             (account_key, provider, provider_window_id, observed_at_ms, cycle_end_ms, used_percent) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                account_key,
                provider,
                window.id,
                observed_at_ms,
                window.resets_at_ms,
                window.used_percent
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The newest snapshot of every reported (`active` or `exhausted`, not `inactive`) window, in
/// account, provider, window order.
pub fn latest_active(conn: &Connection) -> anyhow::Result<Vec<LatestWindow>> {
    let mut stmt = conn.prepare(
        "SELECT s.account_key, s.provider, s.provider_window_id, s.used_percent, s.cycle_end_ms, \
           s.observed_at_ms \
         FROM account_quota_windows w \
         JOIN account_quota_snapshots s \
           ON s.account_key = w.account_key AND s.provider = w.provider \
          AND s.provider_window_id = w.provider_window_id \
         WHERE w.availability IN ('active','exhausted') \
           AND s.observed_at_ms = (SELECT MAX(m.observed_at_ms) FROM account_quota_snapshots m \
             WHERE m.account_key = w.account_key AND m.provider = w.provider \
               AND m.provider_window_id = w.provider_window_id) \
         ORDER BY s.account_key, s.provider, s.provider_window_id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(LatestWindow {
            account_key: row.get(0)?,
            provider: row.get(1)?,
            window_id: row.get(2)?,
            used_percent: row.get(3)?,
            cycle_end_ms: row.get(4)?,
            observed_at_ms: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One window's usage climb over a lookback: the sum of the positive steps between consecutive
/// polls, with a drop read as a reset and left out, beside its newest reading. `climb` is `None`
/// until the window has two points in the lookback, and `watched_ms` is the time between the first
/// and the newest of them.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowClimb {
    pub account_key: String,
    pub provider: String,
    pub window_id: String,
    pub used_percent: f64,
    pub cycle_end_ms: Option<i64>,
    pub climb: Option<f64>,
    pub watched_ms: i64,
}

/// The usage climb of every window with a snapshot at or after `since_ms`, in account, provider,
/// window order. The first reading in the lookback contributes nothing; a poll under the one
/// before it is a reset and adds nothing either.
pub fn window_climb(conn: &Connection, since_ms: i64) -> anyhow::Result<Vec<WindowClimb>> {
    let mut stmt = conn.prepare(
        "SELECT account_key, provider, provider_window_id, used_percent, cycle_end_ms, \
           observed_at_ms \
         FROM account_quota_snapshots \
         WHERE observed_at_ms >= ?1 \
         ORDER BY account_key, provider, provider_window_id, observed_at_ms",
    )?;
    let rows = stmt.query_map(params![since_ms], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, f64>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, i64>(5)?,
        ))
    })?;
    let mut climbs: Vec<WindowClimb> = Vec::new();
    let mut previous: Option<(String, String, String, f64, i64)> = None;
    for row in rows {
        let (account_key, provider, window_id, used_percent, cycle_end_ms, observed_at_ms) = row?;
        if let Some((prev_account, prev_provider, prev_window, prev_used, prev_at)) = &previous
            && *prev_account == account_key
            && *prev_provider == provider
            && *prev_window == window_id
            && let Some(last) = climbs.last_mut()
        {
            let step = if used_percent > *prev_used {
                used_percent - *prev_used
            } else {
                0.0
            };
            last.climb = Some(last.climb.unwrap_or(0.0) + step);
            last.used_percent = used_percent;
            last.cycle_end_ms = cycle_end_ms;
            last.watched_ms += observed_at_ms - *prev_at;
        } else {
            climbs.push(WindowClimb {
                account_key: account_key.clone(),
                provider: provider.clone(),
                window_id: window_id.clone(),
                used_percent,
                cycle_end_ms,
                climb: None,
                watched_ms: 0,
            });
        }
        previous = Some((account_key, provider, window_id, used_percent, observed_at_ms));
    }
    Ok(climbs)
}

/// The newest balance reading of one account.
#[derive(Debug, Clone, PartialEq)]
pub struct BalanceReading {
    pub account_key: String,
    pub provider: String,
    pub remaining: f64,
    pub unit: String,
    pub observed_at_ms: i64,
}

/// Records one balance reading of an account. Recording the same observation again replaces it. A
/// file database hands the reading to the index's writer thread, which writes it with `write_balance`.
pub fn record_balance(
    conn: &Connection,
    account_key: &str,
    provider: &str,
    remaining: f64,
    unit: &str,
    observed_at_ms: i64,
) -> anyhow::Result<()> {
    if let Some(path) = crate::index::record_path(conn) {
        let _ = crate::index::writer(&path).send(crate::index::Job::Balance {
            account_key: account_key.to_owned(),
            provider: provider.to_owned(),
            remaining,
            unit: unit.to_owned(),
            observed_at_ms,
        });
        return Ok(());
    }
    write_balance(conn, account_key, provider, remaining, unit, observed_at_ms)
}

/// Writes one balance reading on `conn`. The index's writer thread calls this.
pub fn write_balance(
    conn: &Connection,
    account_key: &str,
    provider: &str,
    remaining: f64,
    unit: &str,
    observed_at_ms: i64,
) -> anyhow::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO account_balance_readings \
         (account_key, provider, observed_at_ms, remaining, unit) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![account_key, provider, observed_at_ms, remaining, unit],
    )?;
    Ok(())
}

/// The newest balance reading of each account, provider and unit that has one, in account, provider,
/// unit order.
pub fn latest_balance(conn: &Connection) -> anyhow::Result<Vec<BalanceReading>> {
    let mut stmt = conn.prepare(
        "SELECT b.account_key, b.provider, b.remaining, b.unit, b.observed_at_ms \
         FROM account_balance_readings b \
         WHERE b.observed_at_ms = (SELECT MAX(m.observed_at_ms) FROM account_balance_readings m \
           WHERE m.account_key = b.account_key AND m.provider = b.provider AND m.unit = b.unit) \
         ORDER BY b.account_key, b.provider, b.unit",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(BalanceReading {
            account_key: row.get(0)?,
            provider: row.get(1)?,
            remaining: row.get(2)?,
            unit: row.get(3)?,
            observed_at_ms: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}
