//! The runs-out forecast `frank usage` prints: one row per active quota window, one per account
//! balance, and one per `lanes.dailyMaxUsd`, `lanes.refillMaxUsd` or
//! `lanes.refillMaxUsagePercent` cap that is set.

use anyhow::Context;
use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use rusqlite::{Connection, params};
use serde::Serialize;

use super::plan_value::PlanValue;
use super::quota;
use super::query::{self, CostSourceMix, Filter};

/// What a forecast row's `limit` and `used` count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    Usd,
    UsagePercent,
}

/// The thing a forecast row is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Subject {
    Window { account: String, window_id: String },
    Balance { account: String, provider: String, unit: String },
    Daily,
    Refill,
    Lane { id: String },
    Tree { root: String },
}

/// How a forecast row reads: out already, expected to run out before the window resets, reset
/// first, flat (no climb), or nothing to read a rate from yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outlook {
    Out,
    RunsOut,
    ResetsFirst,
    Flat,
    Unknown,
}

/// One forecast row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Forecast {
    pub subject: Subject,
    pub axis: Axis,
    pub limit: f64,
    pub used: f64,
    pub per_hour: Option<f64>,
    pub runs_out_ms: Option<i64>,
    pub resets_ms: Option<i64>,
    pub outlook: Outlook,
    /// API-priced spend of a window row since its cycle began, from the matching plan value.
    pub api_usd: Option<f64>,
    /// The plan value `api_usd` was read from, on a window row that has one, so a caller need not
    /// price the windows again.
    #[serde(skip)]
    pub plan_value: Option<PlanValue>,
}

/// Every forecast row at `now_ms` over `lookback_ms` of stored history. A window row is
/// [`window_forecast`]'s; a balance row its newest remaining and the fall between its first and
/// last readings in the lookback; a Daily or Refill row appears only when its cap is set above 0.
/// The Refill usage row reads the highest window's climb since local midnight, the figure the
/// refill pause compares to `refill_usage_percent`.
pub fn forecast(
    conn: &Connection,
    now_ms: i64,
    lookback_ms: i64,
    daily_usd: Option<f64>,
    refill_usd: Option<f64>,
    refill_usage_percent: Option<f64>,
) -> anyhow::Result<Vec<Forecast>> {
    let hours = lookback_ms as f64 / 3_600_000.0;
    let since_ms = now_ms.saturating_sub(lookback_ms);
    let mut rows = Vec::new();
    let climbs = quota::window_climb(conn, since_ms)?;
    let mut values = super::plan_value::plan_values(conn, now_ms)?;
    for window in quota::latest_active(conn)? {
        // One value per active window, so each is moved onto its own row.
        let plan_value = values
            .iter()
            .position(|value| {
                value.provider == window.provider
                    && value.window_id == window.window_id
                    && value.label == window.account_key
            })
            .map(|index| values.swap_remove(index));
        let mut row = window_forecast(&window, &climbs, lookback_ms);
        row.api_usd = plan_value.as_ref().map(|value| value.api_usd);
        row.plan_value = plan_value;
        rows.push(row);
    }
    // Every balance descriptor is USD today; the unit stays on the subject for JSON readers.
    // A balance row's `limit` is the remaining balance (not a cap) and its `used` is 0.0.
    for balance in quota::latest_balance(conn)? {
        let per_hour = balance_rate(conn, &balance, since_ms, now_ms)?;
        rows.push(forecast_row(
            Subject::Balance {
                account: balance.account_key,
                provider: balance.provider,
                unit: balance.unit,
            },
            Axis::Usd,
            balance.remaining,
            0.0,
            per_hour,
            None,
            now_ms,
        ));
    }
    let usage_cap = refill_usage_percent.filter(|cap| *cap > 0.0);
    let capped = daily_usd.is_some_and(|cap| cap > 0.0)
        || refill_usd.is_some_and(|cap| cap > 0.0)
        || usage_cap.is_some();
    if capped {
        let (day_start_ms, reset_ms) = local_day_bounds(now_ms)?;
        let spent = super::plan_value::metered_split(conn, day_start_ms, now_ms)?
            .metered_cost_nano as f64
            / 1_000_000_000.0;
        let (_, cost_source) = usd_spent(conn, since_ms, now_ms.saturating_add(1))?;
        let lookback = super::plan_value::metered_split(conn, since_ms, now_ms)?
            .metered_cost_nano as f64
            / 1_000_000_000.0;
        let per_hour = if hours > 0.0 && cost_source != CostSourceMix::NonePriced {
            Some(lookback / hours)
        } else {
            None
        };
        for (subject, cap) in [(Subject::Daily, daily_usd), (Subject::Refill, refill_usd)] {
            if let Some(cap) = cap.filter(|cap| *cap > 0.0) {
                rows.push(forecast_row(
                    subject.clone(),
                    Axis::Usd,
                    cap,
                    spent,
                    per_hour,
                    Some(reset_ms),
                    now_ms,
                ));
            }
        }
        if let Some(cap) = usage_cap {
            // The highest window's climb since local midnight, the figure the refill pause
            // compares to the cap, and its rate over the lookback like the USD rows above.
            let climbed = quota::window_climb(conn, day_start_ms)?
                .iter()
                .filter_map(|window| window.climb)
                .reduce(f64::max)
                .unwrap_or(0.0);
            let climb_per_hour = climbs
                .iter()
                .filter_map(|window| window.climb)
                .reduce(f64::max)
                .filter(|_| hours > 0.0)
                .map(|climb| climb / hours);
            rows.push(forecast_row(
                Subject::Refill,
                Axis::UsagePercent,
                cap,
                climbed,
                climb_per_hour,
                Some(reset_ms),
                now_ms,
            ));
        }
    }
    Ok(rows)
}

/// One window's row: its newest reading against 100%, at the points per hour it climbed between the
/// first and the newest reading in `climbs`. There is no rate until those two readings are at least
/// half the lookback apart. The run-out time counts from that reading's own observation, not from
/// now, so an old reading does not project further out than it was. `frank usage`, `frank accounts`
/// and the Costs page all read this.
pub fn window_forecast(
    window: &quota::LatestWindow,
    climbs: &[quota::WindowClimb],
    lookback_ms: i64,
) -> Forecast {
    let per_hour = climbs
        .iter()
        .find(|climb| {
            climb.account_key == window.account_key
                && climb.provider == window.provider
                && climb.window_id == window.window_id
        })
        .filter(|climb| climb.watched_ms > 0 && climb.watched_ms.saturating_mul(2) >= lookback_ms)
        .and_then(|climb| Some(climb.climb? * 3_600_000.0 / climb.watched_ms as f64));
    forecast_row(
        Subject::Window {
            account: window.account_key.clone(),
            window_id: window.window_id.clone(),
        },
        Axis::UsagePercent,
        100.0,
        window.used_percent,
        per_hour,
        window.cycle_end_ms,
        window.observed_at_ms,
    )
}

/// One USD cap row: a cap, its spend and a spend rate per hour over the lookback, in the same
/// [`Forecast`] and [`Outlook`] shape [`forecast_row`] gives the daily and refill caps. No reset:
/// a lane or a lead's tree cap runs until it is raised or the lane ends.
pub fn cap_forecast(
    subject: Subject,
    cap: f64,
    spent: f64,
    per_hour: Option<f64>,
    now_ms: i64,
) -> Forecast {
    forecast_row(subject, Axis::Usd, cap, spent, per_hour, None, now_ms)
}

/// One row, its outlook read in this order: a limit already reached is `Out`, no rate is
/// `Unknown`, a rate of zero or less is `Flat`, a reset before the run-out is `ResetsFirst`, and
/// otherwise it `RunsOut`. A run-out time is given only at a positive rate, and an `Out` row is
/// out now.
fn forecast_row(
    subject: Subject,
    axis: Axis,
    limit: f64,
    used: f64,
    per_hour: Option<f64>,
    resets_ms: Option<i64>,
    now_ms: i64,
) -> Forecast {
    let runs_out_ms = if used >= limit {
        Some(now_ms)
    } else {
        per_hour.filter(|rate| *rate > 0.0).map(|rate| {
            let remaining_ms = ((limit - used) / rate) * 3_600_000.0;
            now_ms.saturating_add(remaining_ms as i64)
        })
    };
    let outlook = if used >= limit {
        Outlook::Out
    } else {
        match per_hour {
            None => Outlook::Unknown,
            Some(rate) if rate > 0.0 => match resets_ms {
                Some(reset) if runs_out_ms.is_some_and(|out| reset < out) => Outlook::ResetsFirst,
                _ => Outlook::RunsOut,
            },
            Some(_) => Outlook::Flat,
        }
    };
    Forecast {
        subject,
        axis,
        limit,
        used,
        per_hour,
        runs_out_ms,
        resets_ms,
        outlook,
        api_usd: None,
        plan_value: None,
    }
}

/// The fall of one balance per hour between its first and last readings in the lookback, or
/// `None` until two readings span a time. A rise (a top-up) is a negative rate, which reads flat.
fn balance_rate(
    conn: &Connection,
    reading: &quota::BalanceReading,
    since_ms: i64,
    now_ms: i64,
) -> anyhow::Result<Option<f64>> {
    let mut stmt = conn.prepare(
        "SELECT remaining, observed_at_ms FROM account_balance_readings \
         WHERE account_key = ?1 AND provider = ?2 AND unit = ?3 \
           AND observed_at_ms >= ?4 AND observed_at_ms <= ?5 \
         ORDER BY observed_at_ms",
    )?;
    let rows = stmt.query_map(
        params![reading.account_key, reading.provider, reading.unit, since_ms, now_ms],
        |row| Ok((row.get::<_, f64>(0)?, row.get::<_, i64>(1)?)),
    )?;
    let mut first = None;
    let mut last = None;
    for row in rows {
        let (remaining, at) = row?;
        if first.is_none() {
            first = Some((remaining, at));
        }
        last = Some((remaining, at));
    }
    let (Some((first_remaining, first_at)), Some((last_remaining, last_at))) = (first, last) else {
        return Ok(None);
    };
    let span_ms = last_at - first_at;
    if span_ms <= 0 {
        return Ok(None);
    }
    Ok(Some((first_remaining - last_remaining) / (span_ms as f64 / 3_600_000.0)))
}

/// USD spent by the calls in `[from_ms, until_ms)`, read the way the spend caps read it: the rollup
/// and the call rows where the rollup does not cover, with how many rows carried a cost.
fn usd_spent(
    conn: &Connection,
    from_ms: i64,
    until_ms: i64,
) -> anyhow::Result<(f64, CostSourceMix)> {
    let filter = Filter {
        since_ms: Some(from_ms),
        until_ms: Some(until_ms),
        ..Filter::default()
    };
    let report = query::report(conn, &filter, None, false)?;
    Ok((
        report.totals.cost_nano as f64 / 1_000_000_000.0,
        report.totals.cost_source,
    ))
}

/// The local day `now_ms` falls on: its first instant and the next local midnight, in epoch ms.
fn local_day_bounds(now_ms: i64) -> anyhow::Result<(i64, i64)> {
    let local = DateTime::<Utc>::from_timestamp_millis(now_ms)
        .with_context(|| format!("{now_ms} ms is out of range"))?
        .with_timezone(&Local);
    let today = local.date_naive();
    let tomorrow = today.succ_opt().context("no day after today")?;
    Ok((local_midnight_ms(today)?, local_midnight_ms(tomorrow)?))
}

/// The first instant of `day` in the local zone. A zone that steps forward at midnight has no
/// 00:00 on that day, so the day starts at the first hour that exists.
fn local_midnight_ms(day: NaiveDate) -> anyhow::Result<i64> {
    (0..24)
        .filter_map(|hour| day.and_hms_opt(hour, 0, 0))
        .find_map(|naive| Local.from_local_datetime(&naive).earliest())
        .map(|at| at.timestamp_millis())
        .with_context(|| format!("no local midnight on {day}"))
}
