use super::cost_split::{self, account_cost_expr, account_tokens_expr, paid_cost_expr};
use super::tokens::{
    AccountSums, KEY_SEP, LANE_KEY, MAX_AGE_MS, MAX_PATCH_SLICES, MODEL_KEY, Measures, PATCH_ROWS,
    Plan, SEAT_KEY, SLICE_MS, TAIL_MS, WINDOW, Window, account_key_expr, add, add_account,
    add_keyed, data_version, scan_filtered, scan_rows,
};
use anyhow::Context;
use frank_panel_wire::{TokenTally, TokenUsage};
use rusqlite::{Connection, params_from_iter};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};

/// The token usage of the calls in `[since_ms, now_ms]`, cut into buckets of one hour for a window of
/// two days or less and of one day beyond that, and of each `TOKEN_RANGES` range before `now_ms`. The
/// widest window is summed once in SQL, grouped at the slice grain of the bucket widths; each window's
/// straddle bucket, when its start falls inside one, is read row by row instead, since a group cannot be
/// split. `None` as `Plan::finish` decides.
pub fn token_usage(
    conn: &Connection,
    since_ms: u64,
    now_ms: u64,
    window_days: u32,
    row_cap: u32,
) -> anyhow::Result<Option<TokenUsage>> {
    let mut plan = Plan::new(since_ms, now_ms, window_days)?;
    let now = plan.now;
    let since = plan.usage.since;
    let min_since = plan.min_since();
    let Plan { usage, windows, .. } = &mut plan;

    // Each window's start may fall inside a slice; calls before the start must be out, so that
    // slice's groups cannot be added whole and are instead read and filtered by row.
    let straddles: Vec<Option<i64>> = std::iter::once(usage.since)
        .chain(windows.iter().map(|w| w.since))
        .map(|since| (since % SLICE_MS != 0).then(|| since / SLICE_MS))
        .collect();
    let straddle_buckets: BTreeSet<i64> = straddles.iter().flatten().copied().collect();

    // One read transaction, so the grouped and straddle reads come from the same snapshot.
    let tx = conn.unchecked_transaction()?;
    let paid = paid_cost_expr("call.provider")?;
    let list = account_cost_expr("call.provider")?;
    let account = account_tokens_expr("call.provider")?;
    let account_key = account_key_expr()?;
    let mut statement = tx.prepare(&format!(
        "SELECT ts_ms / {SLICE_MS} AS bucket, {MODEL_KEY}, {SEAT_KEY}, {LANE_KEY}, COUNT(*), \
         COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
         COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0), \
         COALESCE(SUM(reasoning_tokens), 0), SUM(cost_nano), \
         SUM(CASE WHEN outcome = 'ok' THEN 1 ELSE 0 END), \
         SUM({paid}), SUM({list}), COALESCE(SUM({account}), 0), {account_key} AS account_key \
         FROM call {WINDOW} GROUP BY bucket, 2, 3, 4, account_key"
    ))?;
    let mut rows = statement.query([min_since, now])?;
    while let Some(row) = rows.next()? {
        let bucket: i64 = row.get(0)?;
        let keys = [
            row.get_ref(1)?.as_str()?,
            row.get_ref(2)?.as_str()?,
            row.get_ref(3)?.as_str()?,
        ];
        let count: i64 = row.get(4)?;
        let tokens = |index| row.get::<_, i64>(index).map(|value| value as u64);
        let measures = Measures {
            account_key: row.get_ref(15)?.as_str_or_null()?,
            calls: count as u64,
            ok: row.get::<_, i64>(11)? as u64,
            input: tokens(5)?,
            output: tokens(6)?,
            cache_read: tokens(7)?,
            cache_write: tokens(8)?,
            reasoning: tokens(9)?,
            cost_nano: row.get(10)?,
            paid_cost_nano: row.get(12)?,
            list_cost_nano: row.get(13)?,
            account_tokens: tokens(14)?,
        };
        // The slice's start indexes the series exactly: both are epoch-aligned and the slice width divides
        // every bucket width, so (bucket_ts / width) is the index any row of the group would take. Groups
        // starting before a window's since are out, as are the straddle bucket's, whose rows are read below.
        let bucket_ts = bucket * SLICE_MS;
        if bucket_ts >= usage.since && straddles[0] != Some(bucket) {
            usage.add(bucket_ts, keys, &measures);
        }
        for (window, straddle) in windows.iter_mut().zip(&straddles[1..]) {
            if bucket_ts >= window.since && *straddle != Some(bucket) {
                window.add(bucket_ts, keys, &measures);
            }
        }
    }
    drop(rows);
    drop(statement);

    if !straddle_buckets.is_empty() {
        // Indexed ranges, one per straddle bucket: `ts_ms / SLICE_MS IN (...)` cannot use the ts index, so each
        // bucket is its `[bucket * SLICE_MS, (bucket + 1) * SLICE_MS)` range.
        let filter = format!(
            "WHERE copied = 0 AND ({})",
            straddle_buckets
                .iter()
                .map(|_| "(ts_ms >= ? AND ts_ms < ?)")
                .collect::<Vec<_>>()
                .join(" OR ")
        );
        let range_params: Vec<i64> = straddle_buckets
            .iter()
            .flat_map(|bucket| [bucket * SLICE_MS, (bucket + 1) * SLICE_MS])
            .collect();
        scan_filtered(
            &tx,
            &filter,
            params_from_iter(range_params),
            |ts, keys, measures| {
                // The range query ends at its bucket's end, which may pass `now`; the grouped scan's bound
                // did not, so keep it here.
                if ts > now {
                    return;
                }
                let bucket = ts / SLICE_MS;
                if ts >= usage.since && straddles[0] == Some(bucket) {
                    usage.add(ts, keys, measures);
                }
                for (window, straddle) in windows.iter_mut().zip(&straddles[1..]) {
                    if ts >= window.since && *straddle == Some(bucket) {
                        window.add(ts, keys, measures);
                    }
                }
            },
        )?;
    }
    drop(tx);
    let accounts = take_accounts(&mut plan);
    let mut found = plan.finish(row_cap);
    if let Some(found) = found.as_mut() {
        // Nothing is cached here, so every quota window is read from its rows.
        fill_account_use(
            conn,
            since,
            now,
            &accounts,
            &BTreeMap::new(),
            now + 1,
            found,
        )?;
    }
    Ok(found)
}

/// The account sums of each window of `plan`: the usage window, then each range.
fn take_accounts(plan: &mut Plan) -> Vec<AccountSums> {
    std::iter::once(&mut plan.usage)
        .chain(plan.windows.iter_mut())
        .map(|window| std::mem::take(&mut window.accounts))
        .collect()
}

/// One account's sums over `[start, end]`: the cached `slices` that lie whole inside it, none before
/// `lo`, and the rows of the rest.
fn account_sums(
    conn: &Connection,
    slices: &BTreeMap<i64, Slice>,
    lo: i64,
    now: i64,
    (provider, account): (&str, &str),
    (start, end): (i64, i64),
) -> anyhow::Result<AccountSums> {
    let mut sums = AccountSums::new();
    let first = floor_slice(start.max(lo) + SLICE_MS - 1);
    let stop = floor_slice(end.min(now) + 1);
    let mut edges = [(start, end), (0, -1)];
    if first < stop {
        edges = [(start, first - 1), (stop, end)];
        let prefix = format!("{provider}{KEY_SEP}{account}{KEY_SEP}");
        for slice in slices.range(first..stop).map(|(_, slice)| slice) {
            for (key, sum) in &slice.accounts {
                if key.starts_with(&prefix) {
                    add_account(&mut sums, key, *sum);
                }
            }
        }
    }
    for (from, to) in edges {
        if from <= to {
            scan_filtered(
                conn,
                "WHERE call.provider = ?1 AND call.account = ?2 AND ts_ms >= ?3 AND ts_ms <= ?4 \
                 AND copied = 0",
                rusqlite::params![provider, account, from, to],
                |_, _, measures| measures.add_account_to(&mut sums),
            )?;
        }
    }
    Ok(sums)
}

/// Sets the account-use text of `totals` and of each tally in the given slices, by the tally's exact key:
/// a by-model tally is `provider/model`, a by-seat or by-lane tally its seat or lane. A tally with no text
/// for its key keeps none.
fn apply_use_texts(
    texts: &cost_split::UseTexts,
    totals: Option<&mut TokenTally>,
    models: &mut [TokenTally],
    seats: &mut [TokenTally],
    lanes: &mut [TokenTally],
) {
    if let Some(totals) = totals {
        totals.account_use = texts.totals.clone();
    }
    for tally in models {
        tally.account_use = texts.models.get(&tally.key).cloned();
    }
    for tally in seats {
        tally.account_use = texts.seats.get(&tally.key).cloned();
    }
    for tally in lanes {
        tally.account_use = texts.lanes.get(&tally.key).cloned();
    }
}

/// Fills the account-use text of the usage window (`since..=now`), and of each usage range over its own span
/// before `now`: the totals, the by-model, by-seat and by-lane rows, and the rest rows the ranges fold into `other`.
/// `accounts` holds each window's sums, in that order; a quota window is summed from `slices`, which
/// start at or after `lo`, and the rows beside them.
fn fill_account_use(
    conn: &Connection,
    since: i64,
    now: i64,
    accounts: &[AccountSums],
    slices: &BTreeMap<i64, Slice>,
    lo: i64,
    usage: &mut TokenUsage,
) -> anyhow::Result<()> {
    let windows: Vec<(i64, i64)> = std::iter::once((since, now + 1))
        .chain(usage.ranges.iter().map(|range| {
            (
                now.saturating_sub(i64::try_from(range.span_ms).unwrap_or(i64::MAX)),
                now + 1,
            )
        }))
        .collect();
    let texts = cost_split::use_texts_windows(conn, &windows, accounts, |account, span| {
        account_sums(conn, slices, lo, now, account, span)
    })?;
    let (main, range_texts) = texts
        .split_first()
        .context("account-use texts for the usage window")?;
    apply_use_texts(
        main,
        Some(&mut usage.totals),
        &mut usage.by_model,
        &mut usage.by_seat,
        &mut usage.by_lane,
    );
    for (range, range_text) in usage.ranges.iter_mut().zip(range_texts) {
        apply_use_texts(
            range_text,
            Some(&mut range.totals),
            &mut range.by_model,
            &mut range.by_seat,
            &mut range.by_lane,
        );
        apply_use_texts(
            range_text,
            None,
            &mut range.rest_models,
            &mut range.rest_seats,
            &mut [],
        );
    }
    Ok(())
}

/// A slice's fingerprint: the row count, the sum of `ts_ms`, each token sum, the cost sum, the count of
/// NULL costs, the ok count and the sum of `attribution`, the hash of each row's three keys, all over the
/// same rows the slice's aggregates cover. A slice whose fingerprint is unchanged has the aggregates it was
/// cached with, up to a change that keeps every one of these sums.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    count: i64,
    ts_sum: i64,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
    cost_sum: i64,
    cost_nulls: i64,
    ok: i64,
    attribution: i64,
}

/// The hash of a row's `[model, seat, lane, account]` keys, the last empty for a row with no account
/// key. `slice_fp` weights each group's hash by its row count, so the two sums agree exactly.
fn attribution_hash(keys: [&str; 3], account_key: Option<&str>) -> i64 {
    let mut hasher = DefaultHasher::new();
    keys.hash(&mut hasher);
    account_key.unwrap_or("").hash(&mut hasher);
    hasher.finish() as i64
}

impl Fingerprint {
    fn add_row(&mut self, ts: i64, keys: [&str; 3], m: &Measures) {
        self.count += 1;
        self.attribution = self
            .attribution
            .wrapping_add(attribution_hash(keys, m.account_key));
        self.ts_sum += ts;
        self.input += m.input as i64;
        self.output += m.output as i64;
        self.cache_read += m.cache_read as i64;
        self.cache_write += m.cache_write as i64;
        self.reasoning += m.reasoning as i64;
        match m.cost_nano {
            Some(nano) => self.cost_sum += nano,
            None => self.cost_nulls += 1,
        }
        self.ok += m.ok as i64;
    }

    /// The elementwise sum of two fingerprints.
    fn plus(self, other: Fingerprint) -> Fingerprint {
        Fingerprint {
            count: self.count + other.count,
            ts_sum: self.ts_sum + other.ts_sum,
            input: self.input + other.input,
            output: self.output + other.output,
            cache_read: self.cache_read + other.cache_read,
            cache_write: self.cache_write + other.cache_write,
            reasoning: self.reasoning + other.reasoning,
            cost_sum: self.cost_sum + other.cost_sum,
            cost_nulls: self.cost_nulls + other.cost_nulls,
            ok: self.ok + other.ok,
            attribution: self.attribution.wrapping_add(other.attribution),
        }
    }
}

/// One slice's raw aggregates: its totals and its by-model, by-seat and by-lane tallies, with no `since` filter,
/// and the fingerprint of the rows they cover.
#[derive(Debug, Default)]
struct Slice {
    fp: Fingerprint,
    totals: TokenTally,
    by_model: HashMap<String, TokenTally>,
    by_seat: HashMap<String, TokenTally>,
    by_lane: HashMap<String, TokenTally>,
    accounts: AccountSums,
}

impl Slice {
    fn add(&mut self, ts: i64, keys: [&str; 3], m: &Measures) {
        self.fp.add_row(ts, keys, m);
        add(&mut self.totals, m);
        add_keyed(&mut self.by_model, keys[0], m);
        add_keyed(&mut self.by_seat, keys[1], m);
        add_keyed(&mut self.by_lane, keys[2], m);
        m.add_account_to(&mut self.accounts);
    }

    /// Adds `from`'s rows to this slice, as adding each of them with `add` would have.
    fn absorb(&mut self, from: &Slice) {
        self.fp = self.fp.plus(from.fp);
        merge_tally(&mut self.totals, &from.totals);
        merge_map(&mut self.by_model, &from.by_model);
        merge_map(&mut self.by_seat, &from.by_seat);
        merge_map(&mut self.by_lane, &from.by_lane);
        merge_accounts(&mut self.accounts, &from.accounts);
    }
}

/// The cache of one read: the slices at or after `min_slice` that were complete when `filled_now` was read,
/// with the row marks of `count_from` at that read.
#[derive(Debug)]
struct Filled {
    window_days: u32,
    min_slice: i64,
    /// The `now` of the last full fill; patches keep it, so an hour after a fill the cache refills.
    full_at: i64,
    filled_now: i64,
    /// The `lo` of the last full fill: rows before it are in no window, so they are not counted.
    count_from: i64,
    marks: Marks,
    /// `PRAGMA data_version` at that read.
    data_version: i64,
    slices: BTreeMap<i64, Slice>,
}

/// The slice cache `token_usage_cached` keeps between reads of one connection.
#[derive(Debug, Default)]
pub struct TokenCacheData {
    filled: Option<Filled>,
}

impl TokenCacheData {
    pub fn new() -> Self {
        Self::default()
    }
}

/// The start of the slice holding `ts`.
fn floor_slice(ts: i64) -> i64 {
    ts.div_euclid(SLICE_MS) * SLICE_MS
}

/// The starts of every slice that begins in `[lo, hi]`, `lo` and `hi` as timestamps.
fn starts(lo: i64, hi: i64) -> impl Iterator<Item = i64> {
    (lo.div_euclid(SLICE_MS)..=hi.div_euclid(SLICE_MS)).map(|index| index * SLICE_MS)
}

/// The fingerprint of the slice starting at `start`, summed by the database over the same rows `scan_rows` reads.
/// The rows are grouped by their keys, so each group contributes its row count times its key hash, the same
/// sum `Fingerprint::add_row` builds row by row.
fn slice_fp(conn: &Connection, start: i64) -> anyhow::Result<Fingerprint> {
    let account_key = account_key_expr()?;
    let mut statement = conn.prepare(&format!(
        "SELECT {MODEL_KEY}, {SEAT_KEY}, {LANE_KEY}, COUNT(*), COALESCE(SUM(ts_ms), 0), \
         COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
         COALESCE(SUM(cache_read_tokens), 0), COALESCE(SUM(cache_write_tokens), 0), \
         COALESCE(SUM(reasoning_tokens), 0), COALESCE(SUM(cost_nano), 0), \
         COALESCE(SUM(cost_nano IS NULL), 0), \
         COALESCE(SUM(CASE WHEN outcome = 'ok' THEN 1 ELSE 0 END), 0), {account_key} AS account_key \
         FROM call {WINDOW} GROUP BY 1, 2, 3, account_key"
    ))?;
    let mut fp = Fingerprint::default();
    let mut rows = statement.query([start, start + SLICE_MS - 1])?;
    while let Some(row) = rows.next()? {
        let keys = [
            row.get_ref(0)?.as_str()?,
            row.get_ref(1)?.as_str()?,
            row.get_ref(2)?.as_str()?,
        ];
        let count: i64 = row.get(3)?;
        fp = fp.plus(Fingerprint {
            count,
            attribution: attribution_hash(keys, row.get_ref(13)?.as_str_or_null()?)
                .wrapping_mul(count),
            ts_sum: row.get(4)?,
            input: row.get(5)?,
            output: row.get(6)?,
            cache_read: row.get(7)?,
            cache_write: row.get(8)?,
            reasoning: row.get(9)?,
            cost_sum: row.get(10)?,
            cost_nulls: row.get(11)?,
            ok: row.get(12)?,
        });
    }
    Ok(fp)
}

/// Adds a tally's sums to `into`, as `add` would have added its rows one by one.
fn merge_tally(into: &mut TokenTally, from: &TokenTally) {
    into.calls += from.calls;
    into.input += from.input;
    into.output += from.output;
    into.cache_read += from.cache_read;
    into.cache_write += from.cache_write;
    into.reasoning += from.reasoning;
    if let Some(nano) = from.cost_nano_usd {
        into.cost_nano_usd = Some(into.cost_nano_usd.unwrap_or(0) + nano);
    }
    if let Some(nano) = from.paid_cost_nano_usd {
        into.paid_cost_nano_usd = Some(into.paid_cost_nano_usd.unwrap_or(0) + nano);
    }
    if let Some(nano) = from.list_cost_nano_usd {
        into.list_cost_nano_usd = Some(into.list_cost_nano_usd.unwrap_or(0) + nano);
    }
    if let Some(tokens) = from.account_tokens {
        into.account_tokens = Some(into.account_tokens.unwrap_or(0) + tokens);
    }
    into.ok_calls = match (into.ok_calls, from.ok_calls) {
        (Some(sum), Some(ok)) => Some(sum.saturating_add(ok)),
        (sum, None) => sum,
        (None, ok) => ok,
    };
}

fn merge_map(into: &mut HashMap<String, TokenTally>, from: &HashMap<String, TokenTally>) {
    for (key, tally) in from {
        if let Some(existing) = into.get_mut(key) {
            merge_tally(existing, tally);
        } else {
            let mut fresh = TokenTally {
                key: key.clone(),
                ..TokenTally::default()
            };
            merge_tally(&mut fresh, tally);
            into.insert(key.clone(), fresh);
        }
    }
}

fn merge_accounts(into: &mut AccountSums, from: &AccountSums) {
    for (key, sum) in from {
        add_account(into, key, *sum);
    }
}

/// Adds the slice starting at `ts` to `window`, its series bucket and its totals and tables.
fn merge_slice(window: &mut Window, ts: i64, slice: &Slice) {
    merge_tally(&mut window.totals, &slice.totals);
    merge_tally(
        &mut window.series[(ts / window.bucket - window.first) as usize],
        &slice.totals,
    );
    merge_map(&mut window.by_model, &slice.by_model);
    merge_map(&mut window.by_seat, &slice.by_seat);
    merge_map(&mut window.by_lane, &slice.by_lane);
    merge_accounts(&mut window.accounts, &slice.accounts);
}

/// Whether the row's slice at `k` is answered from the cache rather than read: it lies fully inside
/// `since`, and it is trusted, meaning cached or absorbed and not dirty.
fn served(trusted: &BTreeSet<i64>, since: i64, k: i64) -> bool {
    k >= since && trusted.contains(&k)
}

/// Adds every slice of `slices` that `window` may take whole: the ones that lie fully inside its
/// `since` through the slice that ends at `now`. Callers pass only trusted slices.
fn merge_trusted(window: &mut Window, slices: &BTreeMap<i64, Slice>, now: i64) {
    let first = (window.since + SLICE_MS - 1).div_euclid(SLICE_MS) * SLICE_MS;
    let last = now + 1 - SLICE_MS;
    if first > last {
        return;
    }
    for (&k, slice) in slices.range(first..=last) {
        merge_slice(window, k, slice);
    }
}

/// What a patch does to the cache: the slices to rescan, and the rows appended since the cache for each
/// slice whose fingerprint still matches.
struct Patch {
    /// Slices to rescan: complete ones whose fingerprint moved, and any slice still filling.
    dirty: BTreeSet<i64>,
    /// Appended rows of each trusted slice, to add to the cached aggregate (or to start one).
    absorb: BTreeMap<i64, Slice>,
}

/// What a patch compares to tell an append from any other change to `call`.
#[derive(Debug, Clone, Copy)]
struct Marks {
    /// The rows from a given `ts_ms` on.
    count: i64,
    max_rowid: i64,
    /// The oldest `ts_ms` of the table: it rises when a prune or the byte cap removes rows.
    min_ts: i64,
}

/// The marks, `count` taken from `from` on. One subquery each, so the count is one `ts_ms` range of an index and
/// the other two one seek each, rather than a scan of every row ever kept. The count leaves out copied rows, as
/// the token scans do.
fn row_marks(conn: &Connection, from: i64) -> rusqlite::Result<Marks> {
    conn.query_row(
        "SELECT (SELECT COUNT(*) FROM call WHERE ts_ms >= ?1 AND copied = 0), \
         (SELECT COALESCE(MAX(rowid), 0) FROM call), \
         (SELECT COALESCE(MIN(ts_ms), 0) FROM call)",
        [from],
        |row| {
            Ok(Marks {
                count: row.get(0)?,
                max_rowid: row.get(1)?,
                min_ts: row.get(2)?,
            })
        },
    )
}

/// The patch for a database no other connection has committed to since `prev` was read: every cached slice
/// still holds, so only the slices not complete at that read are read.
fn unchanged_patch(prev: &Filled, lo: i64, now: i64) -> Patch {
    Patch {
        dirty: starts(floor_slice(prev.filled_now + 1).max(lo), now).collect(),
        absorb: BTreeMap::new(),
    }
}

/// The patch that brings `prev` to `now`. `None` when the cache must refill: rows from `count_from` on were
/// deleted or appeared other than by an append, the largest rowid fell, the oldest row went, too many rows
/// arrived, more than `MAX_PATCH_SLICES` complete slices fail their fingerprint, or the database changed
/// without the count or the largest rowid moving. SQLite reuses a deleted rowid, so such a change (a delete
/// with an insert, or an in-place edit) is invisible to the scan of `rowid > max_rowid`.
fn plan_patch(
    conn: &Connection,
    prev: &Filled,
    marks: Marks,
    version: i64,
    lo: i64,
    now: i64,
) -> anyhow::Result<Option<Patch>> {
    let Marks {
        count,
        max_rowid,
        min_ts,
    } = marks;
    let held = prev.marks;
    if count < held.count
        || max_rowid < held.max_rowid
        || min_ts > held.min_ts
        || lo < prev.min_slice
    {
        return Ok(None);
    }
    if version != prev.data_version && count == held.count && max_rowid == held.max_rowid {
        return Ok(None);
    }
    let mut appended: BTreeMap<i64, Slice> = BTreeMap::new();
    let mut seen: i64 = 0;
    let mut counted: i64 = 0;
    scan_filtered(
        conn,
        "WHERE rowid > ?1 AND copied = 0 LIMIT ?2",
        [held.max_rowid, PATCH_ROWS + 1],
        |ts, keys, measures| {
            seen += 1;
            counted += i64::from(ts >= prev.count_from);
            let k = floor_slice(ts);
            if k >= lo && k <= now {
                appended.entry(k).or_default().add(ts, keys, measures);
            }
        },
    )?;
    // A count that rose by more than the appended rows: a row was moved to a later `ts_ms` in place.
    if seen > PATCH_ROWS || count - held.count > counted {
        return Ok(None);
    }

    let mut patch = Patch {
        dirty: BTreeSet::new(),
        absorb: BTreeMap::new(),
    };
    let mut failed = BTreeSet::new();
    let mut affected: BTreeSet<i64> = appended.keys().copied().collect();
    affected.extend(starts(floor_slice(prev.filled_now - TAIL_MS).max(lo), now));
    for k in affected {
        if k + SLICE_MS > now + 1 {
            patch.dirty.insert(k);
            continue;
        }
        let rows = appended.remove(&k).unwrap_or_default();
        let cached_fp = prev.slices.get(&k).map_or(Fingerprint::default(), |s| s.fp);
        if slice_fp(conn, k)? != cached_fp.plus(rows.fp) {
            failed.insert(k);
        } else if rows.fp.count > 0 {
            patch.absorb.insert(k, rows);
        }
    }
    if failed.len() > MAX_PATCH_SLICES {
        return Ok(None);
    }
    patch.dirty.extend(failed);
    Ok(Some(patch))
}

/// `token_usage` answered from the slice cache in `cache`: the same totals, series and tables, reading
/// only the rows of slices that are dirty or not yet complete. The cache is left unchanged on `Err`.
///
/// A refill, on the first read, once the cache is older than `MAX_AGE_MS`, or when no patch can be made, reads
/// its ranges row by row rather than with the grouped scan `token_usage` runs. A patch reads only the appended
/// rows and the slices it checks, so the row scan stays off the path that runs on each change. While `conn`'s
/// `data_version` stands, so does every cached slice, and only the slices not yet complete at the last read are
/// read; `conn` must therefore not write to `call`, since its own commits do not move its `data_version`.
///
/// Known bound: when the row count or the largest rowid moved, a row edited in place, moved to another `ts_ms`,
/// or deleted, in a complete slice outside the last two hours and with no rows appended to it is not seen
/// until the hourly refill. A move also leaves the slice it left stale until then. A commit that deletes and
/// inserts in the same interval, with the count rising, can reuse a freed rowid at or below `max_rowid`; the
/// scan of `rowid > max_rowid` misses that row, so it waits for the hourly refill. A commit that leaves both the
/// count and the largest rowid unchanged refills at once, since `data_version` moved. The fingerprint is a sum
/// of the slice's rows and their key hashes, so offsetting changes inside a checked slice can pass.
pub fn token_usage_cached(
    conn: &Connection,
    cache: &mut TokenCacheData,
    since_ms: u64,
    now_ms: u64,
    window_days: u32,
    row_cap: u32,
) -> anyhow::Result<Option<TokenUsage>> {
    let mut plan = Plan::new(since_ms, now_ms, window_days)?;
    let now = plan.now;
    let since = plan.usage.since;
    let lo = floor_slice(plan.min_since());
    let tx = conn.unchecked_transaction()?;
    // Read first: it opens the snapshot every later read of this transaction sees.
    let version = data_version(&tx)?;
    let usable = cache.filled.as_ref().filter(|f| {
        f.window_days == window_days && now >= f.filled_now && now - f.full_at <= MAX_AGE_MS
    });
    let unchanged = usable.filter(|f| f.data_version == version && lo >= f.min_slice);
    let count_from = usable.map_or(lo, |f| f.count_from);
    let mut marks = match unchanged {
        Some(prev) => prev.marks,
        None => row_marks(&tx, count_from)?,
    };
    let patch = match (unchanged, usable) {
        (Some(prev), _) => Some((prev, unchanged_patch(prev, lo, now))),
        (None, Some(prev)) => plan_patch(&tx, prev, marks, version, lo, now)?.map(|p| (prev, p)),
        (None, None) => None,
    };
    // A refill counts from its own `lo`.
    let count_from = if patch.is_some() {
        count_from
    } else {
        // Only the rows the window has left since `count_from` are read again, not the whole range.
        marks.count -= tx.query_row(
            "SELECT COUNT(*) FROM call WHERE ts_ms >= ?1 AND ts_ms < ?2 AND copied = 0",
            [count_from, lo],
            |row| row.get::<_, i64>(0),
        )?;
        lo
    };
    let (prev, patch) = match patch {
        Some((prev, patch)) => (Some(prev), patch),
        None => (
            None,
            Patch {
                dirty: starts(lo, now).collect(),
                absorb: BTreeMap::new(),
            },
        ),
    };
    let had_prev = prev.is_some();
    let full_at = prev.map_or(now, |p| p.full_at);
    let Patch { dirty, absorb } = patch;

    // The slices the cache answers: the cached and the absorbed ones, less the dirty ones.
    let mut trusted: BTreeSet<i64> = absorb.keys().copied().collect();
    if let Some(prev) = prev {
        trusted.extend(prev.slices.keys().copied().filter(|k| !dirty.contains(k)));
    }

    // Where the scans must read: the partial slice at each window's start, and each run of dirty slices.
    // `call_ts_tokens` indexes `ts_ms`, so each range is one index seek. Ranges are merged when they overlap
    // or touch, so no row is visited twice; each row's decision below skips the slices the cache already answers.
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    for since in std::iter::once(plan.usage.since).chain(plan.windows.iter().map(|w| w.since)) {
        if since <= now && since % SLICE_MS != 0 {
            ranges.push((since, (floor_slice(since) + SLICE_MS - 1).min(now)));
        }
    }
    let mut run: Option<(i64, i64)> = None;
    for &k in &dirty {
        run = match run {
            Some((first, last)) if k == last + SLICE_MS => Some((first, k)),
            Some((first, last)) => {
                ranges.push((first, (last + SLICE_MS - 1).min(now)));
                Some((k, k))
            }
            None => Some((k, k)),
        };
    }
    if let Some((first, last)) = run {
        ranges.push((first, (last + SLICE_MS - 1).min(now)));
    }
    ranges.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (first, last) in ranges {
        match merged.last_mut() {
            Some(current) if first <= current.1 + 1 => current.1 = current.1.max(last),
            _ => merged.push((first, last)),
        }
    }
    let mut fresh: BTreeMap<i64, Slice> = BTreeMap::new();
    let Plan { usage, windows, .. } = &mut plan;
    for (from, to) in merged {
        scan_rows(&tx, from, to, |ts, keys, measures| {
            let k = floor_slice(ts);
            if k + SLICE_MS <= now + 1 && dirty.contains(&k) {
                fresh.entry(k).or_default().add(ts, keys, measures);
            }
            if ts >= usage.since && !served(&trusted, usage.since, k) {
                usage.add(ts, keys, measures);
            }
            for window in windows.iter_mut() {
                if ts >= window.since && !served(&trusted, window.since, k) {
                    window.add(ts, keys, measures);
                }
            }
        })?;
    }

    // Every read has succeeded, so the cache may change now: absorb the appended rows, drop the dirty
    // slices, serve the trusted ones and keep the rescanned aggregates.
    let mut slices = match cache.filled.take() {
        Some(old) if had_prev => old.slices,
        _ => BTreeMap::new(),
    };
    for (k, rows) in absorb {
        slices.entry(k).or_default().absorb(&rows);
    }
    slices.retain(|k, _| *k >= lo && !dirty.contains(k));
    merge_trusted(usage, &slices, now);
    for window in windows.iter_mut() {
        merge_trusted(window, &slices, now);
    }
    slices.extend(fresh);
    let filled = cache.filled.insert(Filled {
        window_days,
        min_slice: lo,
        full_at,
        filled_now: now,
        count_from,
        marks,
        data_version: version,
        slices,
    });
    drop(tx);
    let accounts = take_accounts(&mut plan);
    let mut found = plan.finish(row_cap);
    if let Some(found) = found.as_mut() {
        fill_account_use(conn, since, now, &accounts, &filled.slices, lo, found)?;
    }
    Ok(found)
}
