//! Token usage over the metrics index: the Usage tab's token series and its by-model, by-seat and
//! by-lane tables, cut from the `call` rows in one window. A failed call counts too, since it spent its tokens.

use anyhow::Context;
use frank_panel_wire::{
    DAY_MS, HOUR_MS, TOKEN_RANGES, TokenBucket, TokenRange, TokenTally, TokenUsage,
};
use rusqlite::Connection;
use std::collections::HashMap;

use super::cost_split::{
    account_condition, account_cost_expr, account_tokens_expr, paid_cost_expr,
};

pub use super::tokens_cache::{TokenCacheData, token_usage, token_usage_cached};

/// The call rows of the window, `ts_ms` from `since_ms` through `now_ms`. A copied row is the call it was
/// copied from, so it is left out here and counts once.
pub(super) const WINDOW: &str = "WHERE ts_ms >= ?1 AND ts_ms <= ?2 AND copied = 0";

/// A by-model key: `provider/model`, the served model (or the requested one) under its provider.
pub(super) const MODEL_KEY: &str =
    "COALESCE(provider, 'unknown') || '/' || COALESCE(model_served, model_requested)";

/// A by-seat key: the role, or `unassigned`.
pub(super) const SEAT_KEY: &str = "COALESCE(role, 'unassigned')";

/// A by-lane key: the lane, or `root`.
pub(super) const LANE_KEY: &str = "COALESCE(lane, 'root')";

/// What joins the parts of an account key.
pub(super) const KEY_SEP: char = '\u{1f}';

/// The account key of an account-kind row that names its account: provider, account, then the
/// by-model, by-seat and by-lane keys, joined by `KEY_SEP`; NULL for every other row.
pub(super) fn account_key_expr() -> anyhow::Result<String> {
    let account = account_condition("call.provider")?;
    Ok(format!(
        "CASE WHEN call.account IS NOT NULL AND {account} THEN call.provider || char(31) || call.account \
         || char(31) || {MODEL_KEY} || char(31) || {SEAT_KEY} || char(31) || {LANE_KEY} END"
    ))
}

/// The account-use measures of the rows that share one account key.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct AccountSum {
    /// Input + output + cache tokens.
    pub(super) tokens: i64,
    /// The calls whose outcome is `ok`.
    pub(super) ok: u64,
}

/// The account-use sums of a set of rows, by account key; a key is present when a row has it.
pub(super) type AccountSums = HashMap<String, AccountSum>;

/// Adds `sum` to `key`'s entry, allocating the key only the first time it is seen.
pub(super) fn add_account(sums: &mut AccountSums, key: &str, sum: AccountSum) {
    if let Some(held) = sums.get_mut(key) {
        held.tokens += sum.tokens;
        held.ok += sum.ok;
    } else {
        sums.insert(key.to_string(), sum);
    }
}

/// The width of one slice: the gcd of every series bucket, so no bucket splits a slice. The grouped scan of
/// `token_usage` groups by it, and the cache keeps one aggregate per slice.
pub(super) const SLICE_MS: i64 = 300_000;

/// The last two hours may still change in place, so every slice in them is checked against its fingerprint.
pub(super) const TAIL_MS: i64 = 2 * HOUR_MS as i64;

/// A cache older than this refills instead of patching.
pub(super) const MAX_AGE_MS: i64 = HOUR_MS as i64;

/// More call rows appended since the cache than this refills instead of patching.
pub(super) const PATCH_ROWS: i64 = 200_000;

/// More complete slices failing their fingerprint than this refills instead of rescanning them.
pub(super) const MAX_PATCH_SLICES: usize = 48;

/// The database's data version: it moves when another connection commits an insert, an in-place
/// update or a delete, and never moves on a read of this one, so it is the token totals' cache key.
pub fn data_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0))
}

/// The token measures summed over a set of `call` rows. A NULL token column reads as 0; a NULL cost stays
/// absent. `calls` is 1 for a single row and `ok` is 1 when its outcome is `ok`.
pub(super) struct Measures<'a> {
    /// The account key of the rows, `None` when they have none.
    pub(super) account_key: Option<&'a str>,
    pub(super) calls: u64,
    pub(super) ok: u64,
    pub(super) input: u64,
    pub(super) output: u64,
    pub(super) cache_read: u64,
    pub(super) cache_write: u64,
    pub(super) reasoning: u64,
    pub(super) cost_nano: Option<i64>,
    /// Cost of the paid-kind rows, money the user pays per use; NULL elsewhere.
    pub(super) paid_cost_nano: Option<i64>,
    /// Cost of the account-kind rows at list price; NULL elsewhere.
    pub(super) list_cost_nano: Option<i64>,
    /// Input + output + cache tokens of the account-kind rows.
    pub(super) account_tokens: u64,
}

impl Measures<'_> {
    /// Adds these rows to their account key's entry of `sums`, when they have one.
    pub(super) fn add_account_to(&self, sums: &mut AccountSums) {
        if let Some(key) = self.account_key {
            let sum = AccountSum {
                tokens: self.account_tokens as i64,
                ok: self.ok,
            };
            add_account(sums, key, sum);
        }
    }
}

pub(super) fn add(tally: &mut TokenTally, m: &Measures) {
    tally.calls += m.calls;
    tally.ok_calls = Some(tally.ok_calls.unwrap_or(0) + m.ok);
    tally.input += m.input;
    tally.output += m.output;
    tally.cache_read += m.cache_read;
    tally.cache_write += m.cache_write;
    tally.reasoning += m.reasoning;
    if let Some(nano) = m.cost_nano {
        tally.cost_nano_usd = Some(tally.cost_nano_usd.unwrap_or(0) + nano);
    }
    if let Some(nano) = m.paid_cost_nano {
        tally.paid_cost_nano_usd = Some(tally.paid_cost_nano_usd.unwrap_or(0) + nano);
    }
    if let Some(nano) = m.list_cost_nano {
        tally.list_cost_nano_usd = Some(tally.list_cost_nano_usd.unwrap_or(0) + nano);
    }
    tally.account_tokens = Some(tally.account_tokens.unwrap_or(0) + m.account_tokens);
}

/// Adds the row to `key`'s tally, allocating the key only the first time it is seen.
pub(super) fn add_keyed(map: &mut HashMap<String, TokenTally>, key: &str, m: &Measures) {
    if let Some(tally) = map.get_mut(key) {
        add(tally, m);
        return;
    }
    let mut tally = TokenTally {
        key: key.to_string(),
        ..TokenTally::default()
    };
    add(&mut tally, m);
    map.insert(key.to_string(), tally);
}

/// One window's accumulators, filled from the rows of the single scan.
pub(super) struct Window {
    pub(super) since: i64,
    pub(super) bucket: i64,
    pub(super) first: i64,
    pub(super) totals: TokenTally,
    pub(super) series: Vec<TokenTally>,
    pub(super) by_model: HashMap<String, TokenTally>,
    pub(super) by_seat: HashMap<String, TokenTally>,
    pub(super) by_lane: HashMap<String, TokenTally>,
    pub(super) accounts: AccountSums,
}

impl Window {
    fn new(since: i64, bucket: i64, now: i64) -> Self {
        let first = since / bucket;
        Window {
            since,
            bucket,
            first,
            totals: TokenTally::default(),
            series: vec![TokenTally::default(); (now / bucket - first + 1) as usize],
            by_model: HashMap::new(),
            by_seat: HashMap::new(),
            by_lane: HashMap::new(),
            accounts: AccountSums::new(),
        }
    }

    pub(super) fn add(&mut self, ts: i64, keys: [&str; 3], m: &Measures) {
        add(&mut self.totals, m);
        add(
            &mut self.series[(ts / self.bucket - self.first) as usize],
            m,
        );
        add_keyed(&mut self.by_model, keys[0], m);
        add_keyed(&mut self.by_seat, keys[1], m);
        add_keyed(&mut self.by_lane, keys[2], m);
        m.add_account_to(&mut self.accounts);
    }

    /// The buckets, oldest first: every bucket from the one holding `since` through the one holding
    /// `now`, so a bar's position in the series is its time.
    fn buckets(&self) -> Vec<TokenBucket> {
        let width = self.bucket as u64;
        self.series
            .iter()
            .zip(self.first..)
            .map(|(tally, index)| TokenBucket {
                at_ms: index.max(0) as u64 * width,
                calls: tally.calls,
                input: tally.input,
                output: tally.output,
                cache_read: tally.cache_read,
                cache_write: tally.cache_write,
                reasoning: tally.reasoning,
                cost_nano_usd: tally.cost_nano_usd,
                ok_calls: tally.ok_calls,
                by_model: Vec::new(),
            })
            .collect()
    }
}

/// The groups of a map, most calls first, then by key.
pub(super) fn ranked(map: HashMap<String, TokenTally>) -> Vec<TokenTally> {
    let mut rows: Vec<TokenTally> = map.into_values().collect();
    rows.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.key.cmp(&b.key)));
    rows
}

/// The windows of one read: the usage window and one per `TOKEN_RANGES` range, all ending at `now`.
pub(super) struct Plan {
    pub(super) now: i64,
    window_days: u32,
    bucket_ms: u64,
    pub(super) usage: Window,
    pub(super) windows: Vec<Window>,
}

impl Plan {
    pub(super) fn new(since_ms: u64, now_ms: u64, window_days: u32) -> anyhow::Result<Self> {
        let since = i64::try_from(since_ms).context("since_ms out of range")?;
        let now = i64::try_from(now_ms).context("now_ms out of range")?;
        let bucket_ms = if window_days <= 2 { HOUR_MS } else { DAY_MS };
        let usage = Window::new(since, bucket_ms as i64, now);
        let mut windows = Vec::with_capacity(TOKEN_RANGES.len());
        for spec in &TOKEN_RANGES {
            let range_since = i64::try_from(now_ms.saturating_sub(spec.span_ms))
                .context("since_ms out of range")?;
            windows.push(Window::new(range_since, spec.bucket_ms as i64, now));
        }
        Ok(Plan {
            now,
            window_days,
            bucket_ms,
            usage,
            windows,
        })
    }

    /// The earliest `since` of any window: the scan of the full reference reads from here.
    pub(super) fn min_since(&self) -> i64 {
        self.windows
            .iter()
            .map(|w| w.since)
            .fold(self.usage.since, i64::min)
    }

    /// The token usage of the filled windows. `None` when `window_days` is 0, or when no call falls in the
    /// usage window or in any range: a quiet last day still shows the ranges that hold calls.
    pub(super) fn finish(self, row_cap: u32) -> Option<TokenUsage> {
        let Plan {
            window_days,
            bucket_ms,
            usage,
            windows,
            ..
        } = self;
        let any_call =
            usage.totals.calls > 0 || windows.iter().any(|window| window.totals.calls > 0);
        if window_days == 0 || !any_call {
            return None;
        }
        let ranges = TOKEN_RANGES
            .iter()
            .zip(windows)
            .map(|(spec, window)| {
                let series = window.buckets();
                let (by_model, rest_models) = fold_rest(ranked(window.by_model), row_cap);
                let (by_seat, rest_seats) = fold_rest(ranked(window.by_seat), row_cap);
                TokenRange {
                    range: spec.label.to_string(),
                    span_ms: spec.span_ms,
                    bucket_ms: spec.bucket_ms,
                    series,
                    totals: window.totals,
                    by_model,
                    rest_models,
                    by_seat,
                    rest_seats,
                    by_lane: fold_rest(ranked(window.by_lane), row_cap).0,
                }
            })
            .collect();
        Some(TokenUsage {
            window_days,
            bucket_ms,
            series: usage.buckets(),
            totals: usage.totals,
            by_model: ranked(usage.by_model),
            by_seat: ranked(usage.by_seat),
            by_lane: fold_rest(ranked(usage.by_lane), row_cap).0,
            row_cap,
            ranges,
        })
    }
}

/// Calls `visit` with the timestamp, the three keys and the measures of each `call` row whose
/// `ts_ms` is in `[lo, hi]`.
pub(super) fn scan_rows(
    conn: &Connection,
    lo: i64,
    hi: i64,
    visit: impl FnMut(i64, [&str; 3], &Measures),
) -> anyhow::Result<()> {
    scan_filtered(conn, WINDOW, [lo, hi], visit)
}

/// Calls `visit` with the timestamp, the three keys and the measures of each `call` row that `filter`
/// selects, with `params` bound to its placeholders.
pub(super) fn scan_filtered(
    conn: &Connection,
    filter: &str,
    params: impl rusqlite::Params,
    mut visit: impl FnMut(i64, [&str; 3], &Measures),
) -> anyhow::Result<()> {
    let paid = paid_cost_expr("call.provider")?;
    let list = account_cost_expr("call.provider")?;
    let account = account_tokens_expr("call.provider")?;
    let account_key = account_key_expr()?;
    let mut statement = conn.prepare(&format!(
        "SELECT ts_ms, {MODEL_KEY}, {SEAT_KEY}, {LANE_KEY}, input_tokens, output_tokens, \
         cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_nano, \
         CASE WHEN outcome = 'ok' THEN 1 ELSE 0 END, \
         {paid}, {list}, {account}, {account_key} \
         FROM call {filter}"
    ))?;
    let mut rows = statement.query(params)?;
    while let Some(row) = rows.next()? {
        let ts: i64 = row.get(0)?;
        let keys = [
            row.get_ref(1)?.as_str()?,
            row.get_ref(2)?.as_str()?,
            row.get_ref(3)?.as_str()?,
        ];
        let tokens = |index| {
            row.get::<_, Option<i64>>(index)
                .map(|value| value.unwrap_or(0) as u64)
        };
        let measures = Measures {
            account_key: row.get_ref(14)?.as_str_or_null()?,
            calls: 1,
            ok: row.get::<_, i64>(10)? as u64,
            input: tokens(4)?,
            output: tokens(5)?,
            cache_read: tokens(6)?,
            cache_write: tokens(7)?,
            reasoning: tokens(8)?,
            cost_nano: row.get(9)?,
            paid_cost_nano: row.get(11)?,
            list_cost_nano: row.get(12)?,
            account_tokens: row.get::<_, Option<i64>>(13)?.unwrap_or(0) as u64,
        };
        visit(ts, keys, &measures);
    }
    Ok(())
}

/// The first `row_cap` rows, then one `other` row summing the rest, and the rest's own rows. `row_cap`
/// of 0 keeps every row, and then the rest is empty.
fn fold_rest(rows: Vec<TokenTally>, row_cap: u32) -> (Vec<TokenTally>, Vec<TokenTally>) {
    let cap = row_cap as usize;
    if cap == 0 || rows.len() <= cap {
        return (rows, Vec::new());
    }
    let mut kept = rows;
    let rest = kept.split_off(cap);
    let mut other = sum_tallies(&rest);
    other.key = "other".to_string();
    kept.push(other);
    (kept, rest)
}

/// The sum of `rows`, keyed empty. Cost is `None` when every row's cost is NULL, since `SUM` over only
/// NULLs is NULL.
fn sum_tallies(rows: &[TokenTally]) -> TokenTally {
    let mut sum = TokenTally::default();
    let mut cost: Option<i64> = None;
    let mut paid: Option<i64> = None;
    let mut list: Option<i64> = None;
    let mut account: u64 = 0;
    for row in rows {
        sum.calls += row.calls;
        sum.input += row.input;
        sum.output += row.output;
        sum.cache_read += row.cache_read;
        sum.cache_write += row.cache_write;
        sum.reasoning += row.reasoning;
        if let Some(nano) = row.cost_nano_usd {
            cost = Some(cost.unwrap_or(0) + nano);
        }
        if let Some(ok) = row.ok_calls {
            sum.ok_calls = Some(sum.ok_calls.unwrap_or(0) + ok);
        }
        if let Some(nano) = row.paid_cost_nano_usd {
            paid = Some(paid.unwrap_or(0) + nano);
        }
        if let Some(nano) = row.list_cost_nano_usd {
            list = Some(list.unwrap_or(0) + nano);
        }
        if let Some(tokens) = row.account_tokens {
            account += tokens;
        }
    }
    sum.cost_nano_usd = cost;
    sum.paid_cost_nano_usd = paid;
    sum.list_cost_nano_usd = list;
    sum.account_tokens = Some(account);
    sum
}
