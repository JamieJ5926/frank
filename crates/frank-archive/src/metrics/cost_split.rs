//! The one split of cost and use by provider kind, shared by every metrics reader. `paid` providers
//! charge per use, so their cost is money the user pays. `account` providers sell a plan with a usage
//! limit, so their cost is only what the calls would cost at list price, and their use is read as a
//! share of the plan's window. `local` and `unknown` providers are in neither.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use rusqlite::types::Value;
use rusqlite::{Connection, params_from_iter};
use serde::Serialize;

pub use frank_ai::catalog::{ProviderKind, shipped_provider_kinds};

use super::query::{
    Covered, Filter, GroupBy, ReadSource, Report, conditions, covered_buckets, rollup_conditions,
    where_clause,
};
use super::tokens::{LANE_KEY, MODEL_KEY};

/// The kind of a provider the shipped table names; `unknown` for any other.
pub fn kind_of(provider: &str) -> anyhow::Result<ProviderKind> {
    Ok(shipped_provider_kinds()?
        .get(provider)
        .copied()
        .unwrap_or_default())
}

/// `col IN ('a', 'b')` over the shipped providers of `kind`, or `0` when there are none.
fn kind_condition(col: &str, kind: ProviderKind) -> anyhow::Result<String> {
    let ids: Vec<String> = shipped_provider_kinds()?
        .iter()
        .filter(|(_, shipped)| **shipped == kind)
        .map(|(id, _)| format!("'{}'", id.replace('\'', "''")))
        .collect();
    Ok(if ids.is_empty() {
        "0".to_owned()
    } else {
        format!("{col} IN ({})", ids.join(", "))
    })
}

/// The rows of `col`'s provider that are paid per use.
pub fn paid_condition(col: &str) -> anyhow::Result<String> {
    kind_condition(col, ProviderKind::Paid)
}

/// The rows of `col`'s provider that sell a plan with a usage limit.
pub fn account_condition(col: &str) -> anyhow::Result<String> {
    kind_condition(col, ProviderKind::Account)
}

/// `cost_nano` of the paid rows, NULL elsewhere, so a SUM reads only the money the user pays.
pub fn paid_cost_expr(col: &str) -> anyhow::Result<String> {
    Ok(format!("CASE WHEN {} THEN cost_nano END", paid_condition(col)?))
}

/// `cost_nano` of the account rows, NULL elsewhere: what those calls would cost at list price.
pub fn account_cost_expr(col: &str) -> anyhow::Result<String> {
    Ok(format!("CASE WHEN {} THEN cost_nano END", account_condition(col)?))
}

/// Input + output + cache read + cache write tokens of the account rows, NULL elsewhere.
pub fn account_tokens_expr(col: &str) -> anyhow::Result<String> {
    Ok(format!(
        "CASE WHEN {} THEN COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0) \
         + COALESCE(cache_read_tokens, 0) + COALESCE(cache_write_tokens, 0) END",
        account_condition(col)?
    ))
}

/// One account's usage reading in one window, from its quota snapshot or its response headers.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowEstimate {
    /// The share of the window this group used, in percent. For the report totals it is the
    /// account's own reading.
    pub percent: f64,
    /// The account's own reading of the window, in percent.
    pub account_percent: f64,
    pub observed_at_ms: i64,
    pub resets_at_ms: Option<i64>,
}

/// One account's use in a group, or in the report totals.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountUse {
    pub account: String,
    pub provider: String,
    /// Input + output + cache read + cache write tokens of this account over the report period.
    pub tokens: i64,
    pub five_hour: Option<WindowEstimate>,
    pub weekly: Option<WindowEstimate>,
}

/// The compact text of account use for a table: each window with a reading as `5h 3.2% est`, and
/// each window without one as `1.2B tok`, or `1.2B tok` alone when no window has a reading. With
/// more than one account each line starts `account: <name>`. Use is never shown as dollars.
pub fn account_use_summary(uses: &[AccountUse]) -> String {
    let multiple = uses.len() > 1;
    uses.iter()
        .map(|usage| {
            let mut parts = Vec::new();
            if usage.five_hour.is_none() && usage.weekly.is_none() {
                parts.push(format!("{} tok", tokens_text(usage.tokens)));
            } else {
                for (label, window) in [("5h", &usage.five_hour), ("wk", &usage.weekly)] {
                    match window {
                        Some(window) => {
                            parts.push(format!("{label} {} est", percent_text(window.percent)));
                        }
                        None => parts.push(format!("{label} {} tok", tokens_text(usage.tokens))),
                    }
                }
            }
            let body = parts.join(", ");
            if multiple {
                format!("account: {} {body}", usage.account)
            } else {
                body
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// One decimal below 10 percent, whole percent above.
fn percent_text(percent: f64) -> String {
    if percent < 10.0 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.0}%")
    }
}

/// Two significant digits with K, M, B or T; a count under a thousand is written whole.
fn tokens_text(tokens: i64) -> String {
    const UNITS: [(f64, &str); 4] = [(1e12, "T"), (1e9, "B"), (1e6, "M"), (1e3, "K")];
    let count = tokens as f64;
    for (scale, unit) in UNITS {
        if count >= scale {
            let value = count / scale;
            return if value < 10.0 {
                format!("{value:.1}{unit}")
            } else {
                format!("{value:.0}{unit}")
            };
        }
    }
    tokens.to_string()
}

const FIVE_HOUR_MS: i64 = 18_000_000;
const WEEK_MS: i64 = 604_800_000;

/// One reading of one window of one account.
#[derive(Debug, Clone, Copy)]
struct Reading {
    percent: f64,
    observed_at_ms: i64,
    resets_at_ms: Option<i64>,
}

/// The newest reading of the five-hour window (slot 0) and the weekly window (slot 1).
#[derive(Debug, Default, Clone, Copy)]
struct Readings {
    slots: [Option<Reading>; 2],
}

/// The length of each slot's window.
const SLOT_LENGTH_MS: [i64; 2] = [FIVE_HOUR_MS, WEEK_MS];

/// The tokens one account used in one window: the account's total, and each group's share of it.
struct WindowTokens {
    account: i64,
    groups: HashMap<Option<String>, i64>,
}

/// Adds account use to `report`: the totals when `with_totals` is true, and each group's when
/// `by` names one. Only accounts with a successful call in the report window are listed. An account
/// window's reading comes from the newest `account_quota_snapshots` row, or the newest
/// `anthropic-ratelimit-unified` response header, whichever is later, and a snapshot wins a tie.
/// A reading whose window has reset by the report's end is not shown: it describes a window that is
/// over.
/// A group's percent is the account's reading scaled by the group's share of the account's tokens in
/// that window, an estimate; a window with no group or account tokens gets none.
pub fn attach_account_use(
    conn: &Connection,
    filter: &Filter,
    by: Option<GroupBy>,
    report: &mut Report,
    with_totals: bool,
) -> anyhow::Result<()> {
    let now = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX);
    let since = filter.since_ms.unwrap_or(0);
    let until = filter.until_ms.unwrap_or(now);
    let rollup = report.source == ReadSource::Rollup;
    let active = active_accounts(conn, filter, rollup)?;
    if active.is_empty() {
        return Ok(());
    }
    let mut readings = readings(conn, &active, since, until)?;
    keep_current(&mut readings, until);

    if with_totals {
        let totals = period_rows(conn, filter, None, &active, rollup)?;
        report.totals.account_use = totals
            .into_iter()
            .map(|(_, provider, account, tokens)| {
                let slots = readings
                    .get(&(provider.clone(), account.clone()))
                    .map(|found| found.slots)
                    .unwrap_or_default();
                AccountUse {
                    account,
                    provider,
                    tokens,
                    five_hour: slots[0].map(|reading| direct(&reading)),
                    weekly: slots[1].map(|reading| direct(&reading)),
                }
            })
            .collect();
    }

    let Some(by) = by else {
        return Ok(());
    };
    let mut windows: HashMap<(String, String, usize), WindowTokens> = HashMap::new();
    let mut per_key: HashMap<Option<String>, Vec<AccountUse>> = HashMap::new();
    let groups = period_rows(conn, filter, Some(by), &active, rollup)?;
    for (key, provider, account, tokens) in groups {
        let slots = readings
            .get(&(provider.clone(), account.clone()))
            .map(|found| found.slots)
            .unwrap_or_default();
        let mut estimates = [None, None];
        for (slot, reading) in slots.iter().enumerate() {
            let Some(reading) = reading else {
                continue;
            };
            let id = (provider.clone(), account.clone(), slot);
            if !windows.contains_key(&id) {
                let found = window_tokens(conn, filter, by, &provider, &account, reading, slot)?;
                windows.insert(id.clone(), found);
            }
            let found = &windows[&id];
            estimates[slot] = group_estimate(reading, found, &key);
        }
        let [five_hour, weekly] = estimates;
        per_key.entry(key).or_default().push(AccountUse {
            account,
            provider,
            tokens,
            five_hour,
            weekly,
        });
    }
    for group in &mut report.groups {
        group.totals.account_use = per_key.remove(&group.key).unwrap_or_default();
    }
    Ok(())
}

/// The account-use texts of one window, each keyed by the tally key it is shown on: `models` by
/// `provider/model`, `seats` by seat and `lanes` by lane.
#[derive(Debug, Default, Clone)]
pub struct UseTexts {
    pub totals: Option<String>,
    pub models: HashMap<String, String>,
    pub seats: HashMap<String, String>,
    pub lanes: HashMap<String, String>,
}

/// Account-use text for each window `(since_ms, until_ms)` over the account-kind calls: totals and by
/// model (`provider/model`), seat and lane groups. Lane texts are keyed by the token tally's lane key,
/// `COALESCE(lane, 'root')`, so they match the Usage tab's lane tallies. All windows are read together so
/// the rate-limit and snapshot readings, active accounts and per-account quota-window tokens are queried
/// once. Only the `call` and account-quota tables are read: no temp table and no full report is built, so
/// the read-only daemon feed can run it.
pub fn use_texts_windows(
    conn: &Connection,
    windows: &[(i64, i64)],
) -> anyhow::Result<Vec<UseTexts>> {
    if windows.is_empty() {
        return Ok(Vec::new());
    }
    let span = windows
        .iter()
        .fold((i64::MAX, i64::MIN), |(lo, hi), &(since, until)| {
            (lo.min(since), hi.max(until))
        });
    let active = windows
        .iter()
        .map(|&(since, until)| {
            let filter = Filter {
                since_ms: Some(since),
                until_ms: Some(until),
                ..Filter::default()
            };
            active_accounts(conn, &filter, false)
                .map(|pairs| pairs.into_iter().collect::<HashSet<_>>())
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    if active.iter().all(HashSet::is_empty) {
        return Ok(vec![UseTexts::default(); windows.len()]);
    }
    let mut readings = window_readings(conn, windows, &active, span)?;
    for (found, &(_, until)) in readings.iter_mut().zip(windows) {
        keep_current(found, until);
    }
    let models = period_tokens(conn, windows, &active, span, MODEL_KEY)?;
    let seats = period_tokens(conn, windows, &active, span, GroupBy::Seat.key_sql())?;
    let lanes = period_tokens(conn, windows, &active, span, LANE_KEY)?;
    let mut quota = QuotaCache::new();
    let mut texts = Vec::with_capacity(windows.len());
    for (((models, seats), lanes), readings) in models.iter().zip(&seats).zip(&lanes).zip(&readings)
    {
        texts.push(UseTexts {
            totals: totals_text(models, readings),
            models: group_texts(conn, models, readings, MODEL_KEY, &mut quota)?,
            seats: group_texts(conn, seats, readings, GroupBy::Seat.key_sql(), &mut quota)?,
            lanes: group_texts(conn, lanes, readings, LANE_KEY, &mut quota)?,
        });
    }
    Ok(texts)
}

/// The account-kind tokens of one group key per window: `key -> (provider, account, tokens)` rows, kept
/// for the accounts active in that window with a call in it, zero tokens included. `None` keys a NULL group.
type PeriodMap = HashMap<Option<String>, Vec<(String, String, i64)>>;

/// The readings of each window, from the same sources as `readings`, read for all windows together: one
/// snapshot query over `span`, and one header query per account over `span`. A reading is kept for a
/// window only when its account is active there and its time falls in that window. The caller drops
/// the readings whose window has reset (`keep_current`).
fn window_readings(
    conn: &Connection,
    windows: &[(i64, i64)],
    active: &[HashSet<(String, String)>],
    span: (i64, i64),
) -> anyhow::Result<Vec<HashMap<(String, String), Readings>>> {
    let mut found: Vec<HashMap<(String, String), Readings>> =
        windows.iter().map(|_| HashMap::new()).collect();
    let mut snapshots = conn.prepare(
        "SELECT s.account_key, s.provider, s.provider_window_id, s.used_percent, \
         s.observed_at_ms, s.cycle_end_ms \
         FROM account_quota_snapshots s \
         WHERE s.provider_window_id IN ('five_hour', 'opencode_rolling', 'seven_day', 'opencode_weekly', 'xai_weekly') \
           AND s.observed_at_ms BETWEEN ?1 AND ?2 \
         ORDER BY s.observed_at_ms",
    )?;
    let rows = snapshots.query_map(rusqlite::params![span.0, span.1], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            Reading {
                percent: row.get(3)?,
                observed_at_ms: row.get(4)?,
                resets_at_ms: row.get(5)?,
            },
        ))
    })?;
    for row in rows {
        let (account, provider, window, reading) = row?;
        let Some(slot) = snapshot_slot(&window) else {
            continue;
        };
        let key = (provider, account);
        for i in windows_holding(windows, active, &key, reading.observed_at_ms) {
            let entry = &mut found[i].entry(key.clone()).or_default().slots[slot];
            if entry.is_none_or(|prior| prior.observed_at_ms <= reading.observed_at_ms) {
                *entry = Some(reading);
            }
        }
    }

    // A header reading replaces a snapshot only when it is later, as `readings` does.
    let accounts: BTreeSet<&str> = active
        .iter()
        .flatten()
        .map(|(_, account)| account.as_str())
        .collect();
    let mut headers = conn.prepare(
        "SELECT call.provider, call.ts_ms, call.rate_limit FROM call \
         WHERE call.copied = 0 AND call.account = ?1 AND call.ts_ms BETWEEN ?2 AND ?3 \
           AND call.rate_limit LIKE '%ratelimit-unified%' \
         ORDER BY call.ts_ms DESC",
    )?;
    for account in accounts {
        let rows = headers.query_map(rusqlite::params![account, span.0, span.1], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (provider, observed_at_ms, text) = row?;
            let key = (provider, account.to_owned());
            let held = windows_holding(windows, active, &key, observed_at_ms);
            if held.is_empty() {
                continue;
            }
            // A row whose headers do not parse has no reading; the rest of the feed still counts.
            let Ok(values) = serde_json::from_str::<HashMap<String, String>>(&text) else {
                continue;
            };
            for (slot, tag) in [(0, "5h"), (1, "7d")] {
                let Some(reading) = header_reading(&values, tag, observed_at_ms) else {
                    continue;
                };
                for &i in &held {
                    let entry = &mut found[i].entry(key.clone()).or_default().slots[slot];
                    if entry.is_none_or(|prior| prior.observed_at_ms < observed_at_ms) {
                        *entry = Some(reading);
                    }
                }
            }
        }
    }
    Ok(found)
}

/// The windows `i` in which `key` is an active account and `at` falls in `[since, until]`.
fn windows_holding(
    windows: &[(i64, i64)],
    active: &[HashSet<(String, String)>],
    key: &(String, String),
    at: i64,
) -> Vec<usize> {
    let mut held = Vec::new();
    for (i, (&(since, until), accounts)) in windows.iter().zip(active).enumerate() {
        if at >= since && at <= until && accounts.contains(key) {
            held.push(i);
        }
    }
    held
}

/// The account-kind tokens of each window, per group of `key_sql` over the `call` columns, in one query
/// over `span`: the rows of the active accounts with a call in the window, zero tokens included. Each
/// window reads two columns, its token SUM then its call COUNT. `key_sql` is one of the by-model,
/// by-seat or by-lane keys, so each group's key is its tally key.
fn period_tokens(
    conn: &Connection,
    windows: &[(i64, i64)],
    active: &[HashSet<(String, String)>],
    span: (i64, i64),
    key_sql: &str,
) -> anyhow::Result<Vec<PeriodMap>> {
    let tokens = account_tokens_expr("call.provider")?;
    let mut columns = Vec::with_capacity(windows.len());
    let mut values = Vec::with_capacity(4 * windows.len() + 2);
    for &(since, until) in windows {
        columns.push(format!(
            "SUM(CASE WHEN call.ts_ms >= ? AND call.ts_ms < ? THEN {tokens} ELSE 0 END)"
        ));
        values.push(Value::Integer(since));
        values.push(Value::Integer(until));
        columns.push("COUNT(CASE WHEN call.ts_ms >= ? AND call.ts_ms < ? THEN 1 END)".to_owned());
        values.push(Value::Integer(since));
        values.push(Value::Integer(until));
    }
    values.push(Value::Integer(span.0));
    values.push(Value::Integer(span.1));
    let sql = format!(
        "SELECT {key_sql}, call.provider, call.account, {} FROM call \
         WHERE call.copied = 0 AND call.ts_ms >= ? AND call.ts_ms < ? \
           AND call.account IS NOT NULL AND {} \
         GROUP BY 1, 2, 3 ORDER BY 1, 2, 3",
        columns.join(", "),
        account_condition("call.provider")?
    );
    let mut statement = conn.prepare(&sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut periods: Vec<PeriodMap> = windows.iter().map(|_| HashMap::new()).collect();
    while let Some(row) = rows.next()? {
        let key: Option<String> = row.get(0)?;
        let pair = (row.get::<_, String>(1)?, row.get::<_, String>(2)?);
        for (i, period) in periods.iter_mut().enumerate() {
            let calls: i64 = row.get(4 + 2 * i)?;
            if calls > 0 && active[i].contains(&pair) {
                let tokens: i64 = row.get(3 + 2 * i)?;
                period.entry(key.clone()).or_default().push((
                    pair.0.clone(),
                    pair.1.clone(),
                    tokens,
                ));
            }
        }
    }
    Ok(periods)
}

/// The totals text of one window: each active account's tokens over the window, with its readings.
fn totals_text(
    models: &PeriodMap,
    readings: &HashMap<(String, String), Readings>,
) -> Option<String> {
    // Every by-model row of an account is one of its calls, so the sums are the account's tokens.
    let mut sums: BTreeMap<(String, String), i64> = BTreeMap::new();
    for rows in models.values() {
        for (provider, account, tokens) in rows {
            *sums.entry((provider.clone(), account.clone())).or_default() += tokens;
        }
    }
    let uses: Vec<AccountUse> = sums
        .into_iter()
        .map(|((provider, account), tokens)| {
            let slots = readings
                .get(&(provider.clone(), account.clone()))
                .map(|found| found.slots)
                .unwrap_or_default();
            AccountUse {
                account,
                provider,
                tokens,
                five_hour: slots[0].map(|reading| direct(&reading)),
                weekly: slots[1].map(|reading| direct(&reading)),
            }
        })
        .collect();
    let text = account_use_summary(&uses);
    (!text.is_empty()).then_some(text)
}

/// The account-use text of each group of one grouping, keyed by the group's key. A group with no key has no
/// tally to take it, so it is skipped.
fn group_texts(
    conn: &Connection,
    groups: &PeriodMap,
    readings: &HashMap<(String, String), Readings>,
    key_sql: &'static str,
    quota: &mut QuotaCache,
) -> anyhow::Result<HashMap<String, String>> {
    let mut texts = HashMap::new();
    for (key, rows) in groups {
        let Some(name) = key else {
            continue;
        };
        let mut uses = Vec::with_capacity(rows.len());
        for (provider, account, tokens) in rows {
            let slots = readings
                .get(&(provider.clone(), account.clone()))
                .map(|found| found.slots)
                .unwrap_or_default();
            let mut estimates = [None, None];
            for (slot, reading) in slots.iter().enumerate() {
                let Some(reading) = reading else {
                    continue;
                };
                let (start, end) = quota_span(reading, slot);
                let id = (key_sql, provider.clone(), account.clone(), slot, start, end);
                if !quota.contains_key(&id) {
                    let found = quota_window_tokens(conn, key_sql, provider, account, start, end)?;
                    quota.insert(id.clone(), found);
                }
                estimates[slot] = group_estimate(reading, &quota[&id], key);
            }
            let [five_hour, weekly] = estimates;
            uses.push(AccountUse {
                account: account.clone(),
                provider: provider.clone(),
                tokens: *tokens,
                five_hour,
                weekly,
            });
        }
        let text = account_use_summary(&uses);
        if !text.is_empty() {
            texts.insert(name.clone(), text);
        }
    }
    Ok(texts)
}

/// The span of a reading's quota window: it ends at the reading's time, or at its reset when earlier, and
/// runs back one slot length from the reset (or the end).
fn quota_span(reading: &Reading, slot: usize) -> (i64, i64) {
    let end = reading
        .resets_at_ms
        .map_or(reading.observed_at_ms, |reset| {
            reading.observed_at_ms.min(reset)
        });
    let start = reading
        .resets_at_ms
        .unwrap_or(end)
        .saturating_sub(SLOT_LENGTH_MS[slot]);
    (start, end)
}

/// The tokens one account used over a quota window `[start, end]`, read over the account's whole window
/// as `window_tokens` does: the account's total, and each `key_sql` group's share. An empty window has none.
fn quota_window_tokens(
    conn: &Connection,
    key_sql: &str,
    provider: &str,
    account: &str,
    start: i64,
    end: i64,
) -> anyhow::Result<WindowTokens> {
    if end <= start {
        return Ok(WindowTokens {
            account: 0,
            groups: HashMap::new(),
        });
    }
    let account_total = account_window_tokens(conn, provider, account, start, end)?;
    let (mut conds, mut values) = conditions(&Filter::default());
    scope_to_window(&mut conds, &mut values, provider, account, start, end);
    let group_sql = format!(
        "SELECT {key_sql}, COALESCE(SUM({}), 0) FROM call {} GROUP BY 1",
        account_tokens_expr("call.provider")?,
        where_clause(&conds)
    );
    let mut statement = conn.prepare(&group_sql)?;
    let groups = statement
        .query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    Ok(WindowTokens {
        account: account_total,
        groups,
    })
}

/// The quota windows read within one `use_texts_windows` call, keyed by grouping key SQL, account, slot and
/// span, so a reading shared by several windows or groupings is read once per grouping.
type QuotaCache = HashMap<(&'static str, String, String, usize, i64, i64), WindowTokens>;

/// The totals' estimate of a window: the account's own reading.
fn direct(reading: &Reading) -> WindowEstimate {
    WindowEstimate {
        percent: reading.percent,
        account_percent: reading.percent,
        observed_at_ms: reading.observed_at_ms,
        resets_at_ms: reading.resets_at_ms,
    }
}

/// A group's share of one account window: the reading scaled by the group's tokens over the
/// account's tokens in that window. `None` when either is zero.
fn group_estimate(
    reading: &Reading,
    found: &WindowTokens,
    key: &Option<String>,
) -> Option<WindowEstimate> {
    let group = found.groups.get(key).copied().unwrap_or(0);
    if found.account <= 0 || group <= 0 {
        return None;
    }
    Some(WindowEstimate {
        percent: reading.percent * group as f64 / found.account as f64,
        account_percent: reading.percent,
        observed_at_ms: reading.observed_at_ms,
        resets_at_ms: reading.resets_at_ms,
    })
}

/// Match `query::union_arms`' whole days and partial edges. Only account discovery
/// requires a success; period tokens include failed calls of those active accounts too.
fn account_arms(
    filter: &Filter,
    covered: Option<Covered>,
    rollup_columns: &str,
    call_columns: &str,
    ok_only: bool,
) -> anyhow::Result<(String, Vec<Value>)> {
    let call_arm = |since: Option<i64>, until: Option<i64>| -> anyhow::Result<_> {
        let mut narrowed = filter.clone();
        narrowed.since_ms = since;
        narrowed.until_ms = until;
        let (mut conds, mut values) = conditions(&narrowed);
        conds.push("call.account IS NOT NULL".to_owned());
        if ok_only {
            conds.push(account_condition("call.provider")?);
            conds.push("call.outcome = 'ok'".to_owned());
        } else {
            // Keep SQLite on the short time range rather than the provider's entire history.
            conds.push(account_condition("+call.provider")?);
        }
        let sql = format!("SELECT {call_columns} FROM call {}", where_clause(&conds));
        Ok((sql, values))
    };
    let Some(covered) = covered else {
        return call_arm(filter.since_ms, filter.until_ms);
    };
    let (mut conds, mut values) =
        rollup_conditions(filter, super::rollup::structure_revision(), &covered);
    conds.push("account != ''".to_owned());
    conds.push(account_condition("provider")?);
    if ok_only {
        conds.push("outcome = 'ok'".to_owned());
    }
    let mut arms = vec![format!(
        "SELECT {rollup_columns} FROM rollup {}",
        where_clause(&conds)
    )];
    if let (Some(since), Some(first)) = (filter.since_ms, covered.first)
        && first > since
    {
        let (arm, arm_values) = call_arm(Some(since), Some(first))?;
        arms.push(arm);
        values.extend(arm_values);
    }
    if let (Some(until), Some(end)) = (filter.until_ms, covered.end)
        && until > end
    {
        let (arm, arm_values) = call_arm(Some(end), Some(until))?;
        arms.push(arm);
        values.extend(arm_values);
    }
    Ok((arms.join(" UNION ALL "), values))
}

/// The account-kind `(provider, account)` pairs with a successful call in the report filter.
fn active_accounts(
    conn: &Connection,
    filter: &Filter,
    rollup: bool,
) -> anyhow::Result<Vec<(String, String)>> {
    let (sql, values) = if rollup && let Some(covered) = covered_buckets(filter) {
        let (arms, values) = account_arms(
            filter,
            Some(covered),
            "provider, account",
            "call.provider, call.account",
            true,
        )?;
        let sql = format!("SELECT DISTINCT provider, account FROM ({arms}) ORDER BY 1, 2");
        (sql, values)
    } else {
        let (mut conds, values) = conditions(filter);
        conds.push("call.account IS NOT NULL".to_owned());
        conds.push(account_condition("call.provider")?);
        conds.push("call.outcome = 'ok'".to_owned());
        let sql = format!(
            "SELECT DISTINCT call.provider, call.account FROM call {} ORDER BY 1, 2",
            where_clause(&conds)
        );
        (sql, values)
    };
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The newest reading per active account and window, from quota snapshots and then from the
/// `anthropic-ratelimit-unified` headers of call rows. A header reading replaces a snapshot only
/// when it is later. The caller then drops the readings whose window has reset by the report's end
/// (`keep_current`).
fn readings(
    conn: &Connection,
    active: &[(String, String)],
    since: i64,
    until: i64,
) -> anyhow::Result<HashMap<(String, String), Readings>> {
    let active: HashSet<&(String, String)> = active.iter().collect();
    let mut found: HashMap<(String, String), Readings> = HashMap::new();
    let mut snapshots = conn.prepare(
        "SELECT s.account_key, s.provider, s.provider_window_id, s.used_percent, \
         s.observed_at_ms, s.cycle_end_ms \
         FROM account_quota_snapshots s \
         WHERE s.provider_window_id IN ('five_hour', 'opencode_rolling', 'seven_day', 'opencode_weekly', 'xai_weekly') \
           AND s.observed_at_ms BETWEEN ?1 AND ?2 \
           AND s.observed_at_ms = (SELECT MAX(m.observed_at_ms) FROM account_quota_snapshots m \
             WHERE m.account_key = s.account_key AND m.provider = s.provider \
               AND m.provider_window_id = s.provider_window_id \
               AND m.observed_at_ms BETWEEN ?1 AND ?2)",
    )?;
    let rows = snapshots.query_map(rusqlite::params![since, until], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            Reading {
                percent: row.get(3)?,
                observed_at_ms: row.get(4)?,
                resets_at_ms: row.get(5)?,
            },
        ))
    })?;
    for row in rows {
        let (account, provider, window, reading) = row?;
        let key = (provider, account);
        let Some(slot) = snapshot_slot(&window) else {
            continue;
        };
        if !active.contains(&key) {
            continue;
        }
        found.entry(key).or_default().slots[slot] = Some(reading);
    }

    // Steer SQLite off each provider's whole history: only the rare unified-header rows match,
    // so `+call.provider` lets the partial rate-limit index (or time range) drive the search.
    let providers = account_condition("+call.provider")?;
    let sql = format!(
        "SELECT call.provider, call.account, call.ts_ms, call.rate_limit FROM call \
         WHERE call.copied = 0 AND call.account IS NOT NULL AND {providers} \
           AND call.rate_limit LIKE '%ratelimit-unified%' \
           AND call.ts_ms BETWEEN ?1 AND ?2 \
         ORDER BY call.ts_ms DESC"
    );
    // A header observed before the weekly window's start has reset by `until`, and `keep_current`
    // drops a reading whose reset has passed, so the scan starts at that window's start.
    let scan_since = since.max(until - WEEK_MS);
    let mut headers = conn.prepare(&sql)?;
    let rows = headers.query_map(rusqlite::params![scan_since, until], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    for row in rows {
        let (provider, account, observed_at_ms, text) = row?;
        let key = (provider, account);
        if !active.contains(&key) {
            continue;
        }
        let values: HashMap<String, String> = serde_json::from_str(&text)?;
        for (slot, tag) in [(0, "5h"), (1, "7d")] {
            let Some(reading) = header_reading(&values, tag, observed_at_ms) else {
                continue;
            };
            let entry = &mut found.entry(key.clone()).or_default().slots[slot];
            if entry.is_none_or(|prior| prior.observed_at_ms < observed_at_ms) {
                *entry = Some(reading);
            }
        }
    }
    Ok(found)
}

/// Drops each reading whose window has reset by `at`: a reset at or before `at` means the reading
/// describes a window that is over, so it is no current reading.
fn keep_current(readings: &mut HashMap<(String, String), Readings>, at: i64) {
    for found in readings.values_mut() {
        for slot in &mut found.slots {
            let reset =
                slot.is_some_and(|reading| reading.resets_at_ms.is_some_and(|reset| reset <= at));
            if reset {
                *slot = None;
            }
        }
    }
}

/// The slot of a snapshot's window id: `five_hour` or `opencode_rolling` is the five-hour window;
/// `seven_day`, `opencode_weekly` or `xai_weekly` is the weekly window. Other windows are not read.
fn snapshot_slot(window: &str) -> Option<usize> {
    match window {
        "five_hour" | "opencode_rolling" => Some(0),
        "seven_day" | "opencode_weekly" | "xai_weekly" => Some(1),
        _ => None,
    }
}

/// One window's reading from a response's headers: `anthropic-ratelimit-unified-<tag>-utilization`
/// is a 0..1 fraction, converted to percent here, with its `-reset` in unix seconds. `None` when the
/// utilization header is absent.
fn header_reading(
    headers: &HashMap<String, String>,
    tag: &str,
    observed_at_ms: i64,
) -> Option<Reading> {
    let fraction = headers
        .get(&format!("anthropic-ratelimit-unified-{tag}-utilization"))?
        .parse::<f64>()
        .ok()?;
    let resets_at_ms = headers
        .get(&format!("anthropic-ratelimit-unified-{tag}-reset"))
        .and_then(|text| text.parse::<i64>().ok())
        .map(|seconds| seconds * 1000);
    Some(Reading {
        percent: fraction * 100.0,
        observed_at_ms,
        resets_at_ms,
    })
}

/// Adds the `provider`, `account` and `[start, end]` conditions of one window to a call query.
fn scope_to_window(
    conds: &mut Vec<String>,
    values: &mut Vec<Value>,
    provider: &str,
    account: &str,
    start: i64,
    end: i64,
) {
    conds.push("call.provider = ?".to_owned());
    values.push(Value::Text(provider.to_owned()));
    conds.push("call.account = ?".to_owned());
    values.push(Value::Text(account.to_owned()));
    conds.push("call.ts_ms >= ?".to_owned());
    values.push(Value::Integer(start));
    conds.push("call.ts_ms <= ?".to_owned());
    values.push(Value::Integer(end));
}

/// The tokens of the account-kind rows of the report filter, per `by` key, for the `active`
/// accounts: `(key, provider, account, tokens)`. `None` for `by` reads the totals.
fn period_rows(
    conn: &Connection,
    filter: &Filter,
    by: Option<GroupBy>,
    active: &[(String, String)],
    rollup: bool,
) -> anyhow::Result<Vec<(Option<String>, String, String, i64)>> {
    let key_sql = by.map_or("NULL", GroupBy::key_sql);
    let rollup_key = by.map_or(Some("NULL"), GroupBy::rollup_key_sql);
    let (sql, values) = if rollup && let Some(rollup_key) = rollup_key {
        let rollup_columns = format!(
            "{rollup_key} AS key, provider, account, {} AS tokens",
            account_tokens_expr("provider")?
        );
        let call_columns = format!(
            "{key_sql} AS key, call.provider, call.account, {} AS tokens",
            account_tokens_expr("call.provider")?
        );
        let (arms, values) = account_arms(
            filter,
            covered_buckets(filter),
            &rollup_columns,
            &call_columns,
            false,
        )?;
        let sql = format!(
            "SELECT key, provider, account, COALESCE(SUM(tokens), 0) FROM ({arms}) \
             GROUP BY 1, 2, 3 ORDER BY 1, 2, 3"
        );
        (sql, values)
    } else {
        let (mut conds, values) = conditions(filter);
        conds.push("call.account IS NOT NULL".to_owned());
        conds.push(account_condition("call.provider")?);
        let table_sql = by.map_or("call", GroupBy::table_sql);
        let sql = format!(
            "SELECT {key_sql}, call.provider, call.account, \
             COALESCE(SUM({}), 0) FROM {table_sql} {} GROUP BY 1, 2, 3 ORDER BY 1, 2, 3",
            account_tokens_expr("call.provider")?,
            where_clause(&conds)
        );
        (sql, values)
    };
    let active: HashSet<&(String, String)> = active.iter().collect();
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values), |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut kept = Vec::new();
    for row in rows {
        let (key, provider, account, tokens) = row?;
        if active.contains(&(provider.clone(), account.clone())) {
            kept.push((key, provider, account, tokens));
        }
    }
    Ok(kept)
}

/// The whole UTC days `[first, last)` inside `[start, end]` (inclusive): `first` is the first UTC
/// midnight >= start and `last` is `end + 1` floored to a midnight. `first > last` means the window
/// spans no midnight boundary and its call edges would overlap, so it stays on one `call` read.
fn whole_days(start: i64, end: i64) -> (i64, i64) {
    let day = 86_400_000i64;
    let rem = start.rem_euclid(day);
    let first = if rem == 0 { start } else { start + (day - rem) };
    let end_excl = end.saturating_add(1);
    let last = end_excl - end_excl.rem_euclid(day);
    (first, last)
}

/// One account's tokens over `[start, end]` (inclusive): whole UTC days from `rollup`, and `call`
/// rows for the partial day edges, so no millisecond is dropped or counted twice.
fn account_window_tokens(
    conn: &Connection,
    provider: &str,
    account: &str,
    start: i64,
    end: i64,
) -> anyhow::Result<i64> {
    let (first, last) = whole_days(start, end);
    let end_excl = end.saturating_add(1);
    if first > last {
        return Ok(conn.query_row(
            &format!(
                "SELECT COALESCE(SUM({}), 0) FROM call WHERE call.copied = 0 \
                 AND call.provider = ? AND call.account = ? AND call.ts_ms >= ? AND call.ts_ms <= ?",
                account_tokens_expr("call.provider")?
            ),
            rusqlite::params![provider, account, start, end],
            |row| row.get(0),
        )?);
    }

    let mut arms = Vec::new();
    let mut values = Vec::new();
    if first < last {
        arms.push(format!(
            "SELECT {} AS tokens FROM rollup WHERE structure_revision = ? \
             AND bucket_ms >= ? AND bucket_ms < ? AND provider = ? AND account = ?",
            account_tokens_expr("provider")?
        ));
        values.extend([
            Value::Integer(super::rollup::structure_revision()),
            Value::Integer(first),
            Value::Integer(last),
            Value::Text(provider.to_owned()),
            Value::Text(account.to_owned()),
        ]);
    }
    if start < first {
        arms.push(format!(
            "SELECT {} AS tokens FROM call WHERE call.copied = 0 \
             AND call.provider = ? AND call.account = ? AND call.ts_ms >= ? AND call.ts_ms < ?",
            account_tokens_expr("call.provider")?
        ));
        values.extend([
            Value::Text(provider.to_owned()),
            Value::Text(account.to_owned()),
            Value::Integer(start),
            Value::Integer(first),
        ]);
    }
    if end_excl > last {
        arms.push(format!(
            "SELECT {} AS tokens FROM call WHERE call.copied = 0 \
             AND call.provider = ? AND call.account = ? AND call.ts_ms >= ? AND call.ts_ms <= ?",
            account_tokens_expr("call.provider")?
        ));
        values.extend([
            Value::Text(provider.to_owned()),
            Value::Text(account.to_owned()),
            Value::Integer(last),
            Value::Integer(end),
        ]);
    }
    let sql = format!(
        "SELECT COALESCE(SUM(tokens), 0) FROM ({})",
        arms.join(" UNION ALL ")
    );
    Ok(conn.query_row(&sql, params_from_iter(values), |row| row.get(0))?)
}

/// The tokens one account used in one window of a reading: the account's own total, then each
/// group's share under `by`. The window ends at the reading's time, or at its reset when the reset
/// is earlier, and runs back one window length from the reset (or the end). The denominator is the
/// account's own whole window: it ignores every report filter but provider and account. The groups
/// read the report's other filters (model, lane, session, ...) without its `since`/`until`, so each
/// group's share is taken of that whole window. An empty window has no tokens.
fn window_tokens(
    conn: &Connection,
    filter: &Filter,
    by: GroupBy,
    provider: &str,
    account: &str,
    reading: &Reading,
    slot: usize,
) -> anyhow::Result<WindowTokens> {
    let (start, end) = quota_span(reading, slot);
    if end <= start {
        return Ok(WindowTokens {
            account: 0,
            groups: HashMap::new(),
        });
    }

    // The groups: the report's other filters, over the same whole window. When no other filter
    // narrows the rows and `by` has a rollup key, whole UTC days read `rollup` as the total does.
    let whole = Filter {
        since_ms: None,
        until_ms: None,
        ..filter.clone()
    };
    let unfiltered = whole.session.is_none()
        && whole.model.is_none()
        && whole.provider.is_none()
        && whole.account.is_none()
        && whole.lane.is_none()
        && whole.outcome.is_none()
        && whole.purpose.is_none()
        && whole.tool.is_none();
    let (first, last) = whole_days(start, end);
    if unfiltered
        && first <= last
        && let Some(rollup_key) = by.rollup_key_sql()
    {
        if matches!(by, GroupBy::Provider) {
            let account_total = account_window_tokens(conn, provider, account, start, end)?;
            let mut groups = HashMap::new();
            groups.insert(Some(provider.to_owned()), account_total);
            return Ok(WindowTokens {
                account: account_total,
                groups,
            });
        }
        let end_excl = end.saturating_add(1);
        let mut arms = Vec::new();
        let mut values = Vec::new();
        if first < last {
            arms.push(format!(
                "SELECT {rollup_key} AS key, {} AS tokens FROM rollup \
                 WHERE structure_revision = ? AND bucket_ms >= ? AND bucket_ms < ? \
                 AND provider = ? AND account = ?",
                account_tokens_expr("provider")?
            ));
            values.extend([
                Value::Integer(super::rollup::structure_revision()),
                Value::Integer(first),
                Value::Integer(last),
                Value::Text(provider.to_owned()),
                Value::Text(account.to_owned()),
            ]);
        }
        let call_key = by.key_sql();
        let tokens_expr = account_tokens_expr("call.provider")?;
        let mut edge = |op: &str, from: i64, to: i64| {
            let (mut conds, mut edge_values) = conditions(&whole);
            conds.push("call.provider = ?".to_owned());
            edge_values.push(Value::Text(provider.to_owned()));
            conds.push("call.account = ?".to_owned());
            edge_values.push(Value::Text(account.to_owned()));
            conds.push("call.ts_ms >= ?".to_owned());
            edge_values.push(Value::Integer(from));
            conds.push(format!("call.ts_ms {op} ?"));
            edge_values.push(Value::Integer(to));
            arms.push(format!(
                "SELECT {call_key} AS key, {tokens_expr} AS tokens FROM call {}",
                where_clause(&conds)
            ));
            values.extend(edge_values);
        };
        if start < first {
            edge("<", start, first);
        }
        if end_excl > last {
            edge("<=", last, end);
        }
        let sql = format!(
            "SELECT key, COALESCE(SUM(tokens), 0) FROM ({}) GROUP BY 1",
            arms.join(" UNION ALL ")
        );
        let mut statement = conn.prepare(&sql)?;
        let groups = statement
            .query_map(params_from_iter(values), |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        // Every row in this unfiltered window is in exactly one group and the group query's row
        // set matches the account total query (same copied=0/provider/account/time arms), so the sum
        // of the groups is the account total (checked on live data: 0 diffs across all live quota windows).
        let account_total: i64 = groups.values().copied().sum();
        return Ok(WindowTokens { account: account_total, groups });
    }
    let account_total = account_window_tokens(conn, provider, account, start, end)?;
    let (mut conds, mut values) = conditions(&whole);
    scope_to_window(&mut conds, &mut values, provider, account, start, end);
    let sql = format!(
        "SELECT {}, COALESCE(SUM({}), 0) FROM {} {} GROUP BY 1",
        by.key_sql(),
        account_tokens_expr("call.provider")?,
        by.table_sql(),
        where_clause(&conds)
    );
    let mut statement = conn.prepare(&sql)?;
    let groups = statement
        .query_map(params_from_iter(values), |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    Ok(WindowTokens {
        account: account_total,
        groups,
    })
}
