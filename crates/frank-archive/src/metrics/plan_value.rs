//! The API-priced spend since each active quota window's cycle began, for the `api value` column of
//! `frank accounts`, the metered/plan-covered split of a range, and the running total of recent
//! spend (`day_spend`) that the day's spend reads use.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::quota::{self, LatestWindow};

/// Providers re-state the same window's reset time with sub-second drift (observed spans under
/// 1 s across snapshots of one window). A snapshot whose `cycle_end_ms` lies within this tolerance
/// of the latest is that same reset, not a reset that started a cycle; a real reset moves
/// `cycle_end_ms` by the window's length (5 h, 7 d, or longer).
const CYCLE_END_JITTER_MS: i64 = 60_000;

/// The API-priced spend of one active quota window since its cycle began.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanValue {
    pub label: String,
    pub provider: String,
    pub window_id: String,
    pub cycle_start_ms: Option<i64>,
    pub api_usd: f64,
}

/// The API-priced spend of every active quota window since its cycle began, in active-window order.
/// A window's cycle starts at the previous `cycle_end_ms` stored for it; `cycle_start_ms` stays
/// `None` until one reset is stored, and no reset stored means no cycle to price, so `api_usd` is
/// 0.0. Calls count when their `account` is the window's label and their `ts_ms` falls from the
/// cycle start through `now_ms`.
pub fn plan_values(conn: &Connection, now_ms: i64) -> anyhow::Result<Vec<PlanValue>> {
    let mut values = Vec::new();
    for window in quota::latest_active(conn)? {
        let cycle_start_ms = previous_cycle_end(conn, &window)?;
        let api_usd = match cycle_start_ms {
            Some(start) => {
                let nano: i64 = conn.query_row(
                    "SELECT COALESCE(SUM(cost_nano), 0) FROM call \
                     WHERE account = ?1 AND ts_ms >= ?2 AND ts_ms <= ?3 AND copied = 0",
                    params![window.account_key, start, now_ms],
                    |row| row.get(0),
                )?;
                nano as f64 / 1_000_000_000.0
            }
            None => 0.0,
        };
        values.push(PlanValue {
            label: window.account_key,
            provider: window.provider,
            window_id: window.window_id,
            cycle_start_ms,
            api_usd,
        });
    }
    Ok(values)
}

/// The priced spend over a range, split into metered calls and plan-covered calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeteredSplit {
    /// Priced spend of calls on accounts with no active quota window (metered API calls).
    pub metered_cost_nano: i64,
    /// Priced spend of calls on accounts with an active quota window (plan-covered calls).
    pub plan_api_cost_nano: i64,
}

impl MeteredSplit {
    /// Adds `cost` to the side `account` belongs to. A call is plan-covered when its `account` is
    /// the `account_key` of an active quota window; every other call, including one with no
    /// account, is metered.
    fn add(&mut self, active: &[LatestWindow], account: Option<&str>, cost: i64) {
        let plan_covered = account
            .is_some_and(|account| active.iter().any(|window| window.account_key == account));
        if plan_covered {
            self.plan_api_cost_nano += cost;
        } else {
            self.metered_cost_nano += cost;
        }
    }
}

/// The priced spend of calls with `ts_ms` in `[since_ms, now_ms]`, split into metered calls and
/// plan-covered calls (see `MeteredSplit::add`).
pub fn metered_split(
    conn: &Connection,
    since_ms: i64,
    now_ms: i64,
) -> anyhow::Result<MeteredSplit> {
    let active = quota::latest_active(conn)?;
    let mut stmt = conn.prepare(
        "SELECT account, COALESCE(SUM(cost_nano), 0) FROM call \
         WHERE ts_ms >= ?1 AND ts_ms <= ?2 AND copied = 0 GROUP BY account",
    )?;
    let rows = stmt.query_map(params![since_ms, now_ms], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut split = MeteredSplit {
        metered_cost_nano: 0,
        plan_api_cost_nano: 0,
    };
    for row in rows {
        let (account, cost) = row?;
        split.add(&active, account.as_deref(), cost);
    }
    Ok(split)
}

/// `day_spend` is a running total of `call`: tokens and priced cost per 15-minute UTC slot and
/// account (`''` for none). Every real time zone's midnight falls on a slot boundary. Triggers on
/// `call` keep it, so every writer of a row does, an older build included. Only slots of the last
/// `BACKFILL_MS` before the triggers were created are complete: older slots are never read. A
/// subtraction from a slot with no row does nothing, since only such an older slot lacks one.
fn cap_cost_sql(prefix: &str) -> String {
    format!(
        "CASE WHEN {prefix}billed = 0 THEN 0 WHEN {prefix}billed IS NULL AND {prefix}provider = '{CHATGPT_PROVIDER}' THEN 0 ELSE COALESCE({prefix}cost_nano, 0) END"
    )
}

fn day_spend_trigger_ddls() -> [(&'static str, String); 3] {
    let new_cap = cap_cost_sql("NEW.");
    let old_cap = cap_cost_sql("OLD.");
    [
        (
            "day_spend_ai",
            format!(
                r#"CREATE TRIGGER day_spend_ai AFTER INSERT ON call BEGIN
  INSERT INTO day_spend (slot_ms, account, priced, input_tokens, output_tokens, cost_nano, cap_cost_nano)
  VALUES (NEW.ts_ms - NEW.ts_ms % 900000, COALESCE(NEW.account, ''),
    NEW.cost_nano IS NOT NULL, COALESCE(NEW.input_tokens, 0), COALESCE(NEW.output_tokens, 0),
    COALESCE(NEW.cost_nano, 0), {new_cap})
  ON CONFLICT (slot_ms, account) DO UPDATE SET priced = priced + excluded.priced,
    input_tokens = input_tokens + excluded.input_tokens,
    output_tokens = output_tokens + excluded.output_tokens,
    cost_nano = cost_nano + excluded.cost_nano,
    cap_cost_nano = cap_cost_nano + excluded.cap_cost_nano;
END"#
            ),
        ),
        (
            "day_spend_ad",
            format!(
                r#"CREATE TRIGGER day_spend_ad AFTER DELETE ON call BEGIN
  UPDATE day_spend SET priced = priced - (OLD.cost_nano IS NOT NULL),
    input_tokens = input_tokens - COALESCE(OLD.input_tokens, 0),
    output_tokens = output_tokens - COALESCE(OLD.output_tokens, 0),
    cost_nano = cost_nano - COALESCE(OLD.cost_nano, 0),
    cap_cost_nano = cap_cost_nano - {old_cap}
  WHERE slot_ms = OLD.ts_ms - OLD.ts_ms % 900000 AND account = COALESCE(OLD.account, '');
END"#
            ),
        ),
        (
            "day_spend_au",
            format!(
                r#"CREATE TRIGGER day_spend_au
AFTER UPDATE OF ts_ms, account, provider, input_tokens, output_tokens, cost_nano, billed ON call BEGIN
  UPDATE day_spend SET priced = priced - (OLD.cost_nano IS NOT NULL),
    input_tokens = input_tokens - COALESCE(OLD.input_tokens, 0),
    output_tokens = output_tokens - COALESCE(OLD.output_tokens, 0),
    cost_nano = cost_nano - COALESCE(OLD.cost_nano, 0),
    cap_cost_nano = cap_cost_nano - {old_cap}
  WHERE slot_ms = OLD.ts_ms - OLD.ts_ms % 900000 AND account = COALESCE(OLD.account, '');
  INSERT INTO day_spend (slot_ms, account, priced, input_tokens, output_tokens, cost_nano, cap_cost_nano)
  VALUES (NEW.ts_ms - NEW.ts_ms % 900000, COALESCE(NEW.account, ''),
    NEW.cost_nano IS NOT NULL, COALESCE(NEW.input_tokens, 0), COALESCE(NEW.output_tokens, 0),
    COALESCE(NEW.cost_nano, 0), {new_cap})
  ON CONFLICT (slot_ms, account) DO UPDATE SET priced = priced + excluded.priced,
    input_tokens = input_tokens + excluded.input_tokens,
    output_tokens = output_tokens + excluded.output_tokens,
    cost_nano = cost_nano + excluded.cost_nano,
    cap_cost_nano = cap_cost_nano + excluded.cap_cost_nano;
END"#
            ),
        ),
    ]
}

fn day_spend_ddl() -> String {
    let triggers = day_spend_trigger_ddls();
    format!(
        r#"
DROP TRIGGER IF EXISTS day_spend_ai;
DROP TRIGGER IF EXISTS day_spend_ad;
DROP TRIGGER IF EXISTS day_spend_au;
DROP TABLE IF EXISTS day_spend;
CREATE TABLE day_spend (
  slot_ms INTEGER NOT NULL, account TEXT NOT NULL DEFAULT '', priced INTEGER NOT NULL,
  input_tokens INTEGER NOT NULL, output_tokens INTEGER NOT NULL, cost_nano INTEGER NOT NULL,
  cap_cost_nano INTEGER NOT NULL,
  PRIMARY KEY (slot_ms, account)
) WITHOUT ROWID;
{};
{};
{};
"#,
        triggers[0].1, triggers[1].1, triggers[2].1
    )
}

/// The shipped ChatGPT plan-login provider id: its priced calls are list value only, and the
/// prompt cap and the lane USD ceilings leave out calls with unknown billing basis. The prompt
/// cap also uses explicit `billed` values when present.
pub const CHATGPT_PROVIDER: &str = "chatgpt";

/// Two days: longer than any day in progress, local or UTC, a 25-hour one included.
const BACKFILL_MS: i64 = 2 * 86_400_000;

/// Whether all three `day_spend` triggers are on `call` with the current definitions. A dropped
/// or rebuilt `call` loses them, and an older cap rule leaves their definitions stale.
pub fn day_spend_ready(conn: &Connection) -> anyhow::Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'call' \
         AND name IN ('day_spend_ai', 'day_spend_ad', 'day_spend_au')",
    )?;
    let actual: Vec<(String, Option<String>)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (name, expected_sql) in day_spend_trigger_ddls() {
        let expected = normalized_sql(&expected_sql);
        if !actual.iter().any(|(actual_name, actual_sql)| {
            actual_name == name
                && actual_sql.as_deref().is_some_and(|sql| normalized_sql(sql) == expected)
        }) {
            return Ok(false);
        }
    }
    let has_cap_cost: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('day_spend') WHERE name = 'cap_cost_nano')",
        [],
        |row| row.get(0),
    )?;
    Ok(has_cap_cost)
}

fn normalized_sql(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Creates `day_spend` and its triggers and fills it from the recent `call` rows, when any trigger
/// is missing, in one write transaction so no write falls between the fill and the triggers. `conn`
/// must be writable when the triggers are missing; otherwise this only reads.
pub fn ensure_day_spend(conn: &Connection) -> anyhow::Result<()> {
    if day_spend_ready(conn)? {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Another process may have built it since the first check.
    if !day_spend_ready(&tx)? {
        tx.execute_batch(&day_spend_ddl())?;
        let since_ms = i64::try_from(frank_types::now_ms()).unwrap_or(i64::MAX) - BACKFILL_MS;
        tx.execute(
            &format!(
                "INSERT INTO day_spend \
                 (slot_ms, account, priced, input_tokens, output_tokens, cost_nano, cap_cost_nano) \
                 SELECT ts_ms - ts_ms % 900000, COALESCE(account, ''), COUNT(cost_nano), \
                   COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), \
                   COALESCE(SUM(cost_nano), 0), \
                   COALESCE(SUM({}), 0) \
                 FROM call WHERE ts_ms >= ?1 GROUP BY 1, 2",
                cap_cost_sql("")
            ),
            params![since_ms],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// The spend the prompt cap counts, for calls with `ts_ms >= since_ms`: calls with `billed = 1`
/// count, `billed = 0` do not, and NULL keeps the base rule (ChatGPT excluded, other providers
/// counted). `since_ms` is a local or UTC midnight of a day in progress; `ensure_day_spend` has
/// run on this index.
pub fn day_cost_nano(conn: &Connection, since_ms: i64) -> anyhow::Result<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(cap_cost_nano), 0) FROM day_spend WHERE slot_ms >= ?1",
        params![since_ms],
        |row| row.get(0),
    )?)
}

/// The metered spend that comes from the shipped ChatGPT plan-login provider, for calls with
/// `ts_ms` in `[since_ms, now_ms]`: the priced cost of its calls whose account has no active
/// quota window, the ones `MeteredSplit::add` counts as metered. This unit gave that provider
/// stored prices, so the lane USD ceilings leave it out; every other call counts as before.
pub fn chatgpt_metered_cost_nano(
    conn: &Connection,
    since_ms: i64,
    now_ms: i64,
) -> anyhow::Result<i64> {
    let active = quota::latest_active(conn)?;
    let mut stmt = conn.prepare(
        "SELECT account, COALESCE(SUM(cost_nano), 0) FROM call \
         WHERE ts_ms >= ?1 AND ts_ms <= ?2 AND copied = 0 AND provider = ?3 GROUP BY account",
    )?;
    let rows = stmt.query_map(params![since_ms, now_ms, CHATGPT_PROVIDER], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut total = 0i64;
    for row in rows {
        let (account, cost) = row?;
        let plan_covered = account
            .as_deref()
            .is_some_and(|account| active.iter().any(|window| window.account_key == account));
        if !plan_covered {
            total += cost;
        }
    }
    Ok(total)
}

/// What the calls since a day's start add up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayTotals {
    /// Input plus output tokens of every call with `ts_ms >= since_ms`.
    pub tokens: u64,
    /// Whether any of those calls carries a cost.
    pub priced: bool,
    /// The priced spend of the calls with `ts_ms` in `[since_ms, now_ms]`.
    pub split: MeteredSplit,
}

/// The day's totals from `day_spend`, read in one snapshot; `since_ms` as for `day_cost_nano`. The
/// calls stamped after `now_ms`, normally none, are taken back out of the split from `call`.
pub fn day_totals(conn: &Connection, since_ms: i64, now_ms: i64) -> anyhow::Result<DayTotals> {
    let tx = conn.unchecked_transaction()?;
    let active = quota::latest_active(&tx)?;
    let mut totals = DayTotals {
        tokens: 0,
        priced: false,
        split: MeteredSplit {
            metered_cost_nano: 0,
            plan_api_cost_nano: 0,
        },
    };
    let mut stmt = tx.prepare(
        "SELECT account, SUM(input_tokens), SUM(output_tokens), SUM(priced), SUM(cost_nano) \
         FROM day_spend WHERE slot_ms >= ?1 GROUP BY account",
    )?;
    let mut rows = stmt.query(params![since_ms])?;
    while let Some(row) = rows.next()? {
        let account: String = row.get(0)?;
        let tokens = row.get::<_, i64>(1)? + row.get::<_, i64>(2)?;
        totals.tokens += u64::try_from(tokens).unwrap_or(0);
        totals.priced |= row.get::<_, i64>(3)? > 0;
        let account = (!account.is_empty()).then_some(account.as_str());
        totals.split.add(&active, account, row.get(4)?);
    }
    // One lower bound and no GROUP BY, so this stays a range seek on the ts_ms index.
    let mut stmt = tx.prepare(
        "SELECT account, cost_nano FROM call WHERE ts_ms > ?1 AND cost_nano IS NOT NULL",
    )?;
    let mut rows = stmt.query(params![now_ms.max(since_ms - 1)])?;
    while let Some(row) = rows.next()? {
        let account: Option<String> = row.get(0)?;
        totals
            .split
            .add(&active, account.as_deref(), -row.get::<_, i64>(1)?);
    }
    Ok(totals)
}

/// The previous `cycle_end_ms` stored for `window`: the newest snapshot before its latest one whose
/// `cycle_end_ms` is more than `CYCLE_END_JITTER_MS` away from the latest's (or any stored one when
/// the latest has none). `None` when no reset is stored.
fn previous_cycle_end(conn: &Connection, window: &LatestWindow) -> anyhow::Result<Option<i64>> {
    let mut stmt = conn.prepare(
        "SELECT cycle_end_ms FROM account_quota_snapshots \
         WHERE account_key = ?1 AND provider = ?2 AND provider_window_id = ?3 \
           AND observed_at_ms < ?4 AND cycle_end_ms IS NOT NULL \
           AND (?5 IS NULL OR ABS(cycle_end_ms - ?5) > ?6) \
         ORDER BY observed_at_ms DESC LIMIT 1",
    )?;
    let found = stmt
        .query_row(
            params![
                window.account_key,
                window.provider,
                window.window_id,
                window.observed_at_ms,
                window.cycle_end_ms,
                CYCLE_END_JITTER_MS
            ],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    Ok(found)
}
