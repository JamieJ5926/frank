//! The day's spend for the refill pool and admission: the one cache of it, the daily-ceiling verdict,
//! the refill window's budget, and the `frank status` view.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::Context;
use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use frank_archive::metrics::{self, plan_value, quota};
use frank_rpc::protocol::DailySpend;
use frank_settings::lanes::LanesSettings;
use frank_settings::metrics::MetricsSettings;

use super::refill::{arm, retry_delay};
use super::runtime::LaneRuntime;
use crate::orch::budget::Budget;

/// What the local day has spent so far: priced cost in nano-USD (`None` when no call in the day
/// carries a cost), input plus output tokens, and the highest usage climb of any window since
/// local midnight (`None` when no window has two points in the day). `measure` is the one reader
/// of the index for it.
#[derive(Clone, Copy)]
pub(crate) struct DaySpend {
    pub cost_nano: Option<i64>,
    pub tokens: u64,
    pub usage_climb: Option<f64>,
}

/// Why a refresh of the day's spend did not produce a reading.
enum RefreshFailure {
    /// The metrics index was locked when the refresh read it, so the cache keeps the last good
    /// same-day reading, if there is one.
    Locked(String),
    /// Any other failure: no last good reading covers it, so the cache fails closed.
    Other(String),
}

/// The day's spend as the last refresh left it: the local day it is for, when it was read, what
/// the read found, and the last good reading for that day (kept when a later refresh fails).
struct Measured {
    date: NaiveDate,
    at: Instant,
    result: Result<DaySpend, RefreshFailure>,
    last_good: Option<DaySpend>,
}

/// The one cache of the day's spend, held by `LaneRuntime`. Admission, `Daemon::status` and the
/// refill pool read it and never open the index or walk the session tree themselves: a reader that
/// finds it cold or stale starts one refresh, and at most one refresh runs at a time. A refresh
/// that fails on a metrics-index lock keeps and reuses the last good same-day reading (the daily
/// cap still applies to it); any other failure, or a lock with no good reading, fails closed.
#[derive(Default)]
pub(crate) struct SpendCache {
    measured: RefCell<Option<Measured>>,
    refreshing: Cell<bool>,
}

/// True when a daily ceiling is set, which is when admission and the status line read the day's
/// spend.
pub(crate) fn ceiling_set(lanes: &LanesSettings) -> bool {
    lanes.daily_max_usd > 0.0 || lanes.daily_max_tokens > 0
}

/// True when a daily ceiling or the refill usage climb cap makes the cached day's spend worth
/// keeping warm. Admission reads only `ceiling_set`: the usage cap is a pause only.
fn spend_measured(lanes: &LanesSettings) -> bool {
    ceiling_set(lanes) || lanes.refill_max_usage_percent > 0
}

/// The day's spend from the cache. `Ok(None)` when the cache holds no measurement for `day`, or,
/// with `fresh_only`, when the one it holds is older than `lanes.dailySpendRefreshSecs`: admission
/// passes `fresh_only` and refuses until a refresh lands. Otherwise the last reading is returned,
/// stale or not, while a refresh runs; `Err` is that reading's failure. A refresh that failed on a
/// metrics-index lock still returns the last good same-day reading (stale or fresh, admission or
/// not), so the daily verdict and cap still apply to it; a lock with no good reading, and every
/// other failure, fail closed as above. A refresh starts whenever the cache is cold or stale.
pub(crate) fn cached_day_spend(
    rt: &Rc<LaneRuntime>,
    lanes: &LanesSettings,
    day: &LocalDay,
    fresh_only: bool,
) -> anyhow::Result<Option<DaySpend>> {
    let measured = rt.daily_spend().measured.borrow();
    let same_day = measured
        .as_ref()
        .filter(|measured| measured.date == day.date);
    let fresh = same_day.is_some_and(|measured| {
        measured.at.elapsed() < Duration::from_secs(lanes.daily_spend_refresh_secs)
    });
    // Admission refuses a reading older than `lanes.dailySpendRefreshSecs`; `frank status` and the
    // refill read the last one while a refresh runs. A locked refresh reuses the last good
    // same-day reading even for admission, so the cap is applied to it rather than refusing.
    let read: Result<Option<DaySpend>, String> = match same_day {
        None => Ok(None),
        Some(measured) => match &measured.result {
            Ok(spend) => Ok((!fresh_only || fresh).then_some(*spend)),
            Err(RefreshFailure::Locked(message)) => match measured.last_good {
                Some(spend) => Ok(Some(spend)),
                None if !fresh_only || fresh => Err(message.clone()),
                None => Ok(None),
            },
            Err(RefreshFailure::Other(message)) if !fresh_only || fresh => Err(message.clone()),
            Err(RefreshFailure::Other(_)) => Ok(None),
        },
    };
    drop(measured);
    if !fresh {
        refresh(rt, day);
    }
    match read {
        Ok(spend) => Ok(spend),
        Err(error) => anyhow::bail!(error),
    }
}

/// Start one refresh of the cache for `day`, unless one is in flight. An existing metrics index is
/// opened read-only, and a missing one (a fresh agent dir) is created and caught up by this
/// read; the day's spend is read on a blocking thread. The result is stored when it arrives. Only
/// owned inputs cross to that thread. A metrics-index lock is classified as
/// `RefreshFailure::Locked`; any other measure error or a join failure is `RefreshFailure::Other`.
fn refresh(rt: &Rc<LaneRuntime>, day: &LocalDay) {
    let cache = rt.daily_spend();
    if cache.refreshing.replace(true) {
        return;
    }
    let setup = &rt.generation().setup;
    let inputs = match setup.sessions_root(None) {
        Ok(root) => MeasureInputs {
            root,
            parts: setup.index_parts(),
            backfill_bytes: rt
                .generation()
                .settings()
                .get::<frank_settings::session_search::SessionSearchSettings>()
                .backfill_bytes_per_pass,
        },
        Err(error) => {
            finish(
                rt,
                day.date,
                Err(RefreshFailure::Other(format!("{error:#}"))),
            );
            return;
        }
    };
    let location = setup.index_location();
    let date = day.date;
    let since_ms = day.since_ms;
    let rt = Rc::clone(rt);
    crate::slow_step::spawn_named("refill_spend_day_read", async move {
        let read = tokio::task::spawn_blocking(move || measure(&location, since_ms, inputs)).await;
        let result = match read {
            Ok(Ok(spend)) => Ok(spend),
            Ok(Err(error)) => Err(classify(error)),
            Err(error) => Err(RefreshFailure::Other(format!(
                "the spend read did not finish: {error}"
            ))),
        };
        finish(&rt, date, result);
    });
}

/// Classify a `measure` error: a metrics-index lock is `RefreshFailure::Locked`, any other
/// failure is `RefreshFailure::Other`.
fn classify(error: anyhow::Error) -> RefreshFailure {
    let locked = frank_archive::session_archive::LostCause::of_error(&error)
        == Some(frank_archive::session_archive::LostCause::DatabaseLock);
    let message = format!("{error:#}");
    if locked {
        RefreshFailure::Locked(message)
    } else {
        RefreshFailure::Other(message)
    }
}

/// Store a refresh's result and free the in-flight slot. A failed read is logged here, once per
/// refresh. A good reading becomes `last_good`; a failed refresh keeps the previous same-day
/// `last_good` so a metrics-index lock can reuse it, and otherwise fails closed.
fn finish(rt: &LaneRuntime, date: NaiveDate, result: Result<DaySpend, RefreshFailure>) {
    if let Err(error) = &result {
        let message = match error {
            RefreshFailure::Locked(message) | RefreshFailure::Other(message) => message,
        };
        eprintln!("frank-daemon: daily spend: {message}");
    }
    let cache = rt.daily_spend();
    let last_good = match &result {
        Ok(spend) => Some(*spend),
        Err(_) => cache
            .measured
            .borrow()
            .as_ref()
            .filter(|measured| measured.date == date)
            .and_then(|measured| measured.last_good),
    };
    *cache.measured.borrow_mut() = Some(Measured {
        date,
        at: Instant::now(),
        result,
        last_good,
    });
    cache.refreshing.set(false);
}

/// Measure the first reading at daemon start, before this returns, so admission never sees a cold
/// cache when the accept loop opens. This costs daemon start the duration of one spend read.
/// Nothing is read when no daily or refill usage cap is set or `metrics.enabled` is false. When
/// the usage climb cap is the only cap, this also starts the periodic refresh the daily spend
/// timer would otherwise run only for a daily ceiling.
pub fn warm_daily_spend(rt: &Rc<LaneRuntime>) -> anyhow::Result<()> {
    let lanes = rt.settings().get::<LanesSettings>();
    if !spend_measured(lanes) || !rt.settings().get::<MetricsSettings>().enabled {
        return Ok(());
    }
    let day = LocalDay::of(Local::now())?;
    if !rt.daily_spend().refreshing.replace(true) {
        let setup = &rt.generation().setup;
        let result = match setup.sessions_root(None) {
            Ok(root) => {
                let inputs = MeasureInputs {
                    root,
                    parts: setup.index_parts(),
                    backfill_bytes: rt
                        .generation()
                        .settings()
                        .get::<frank_settings::session_search::SessionSearchSettings>()
                        .backfill_bytes_per_pass,
                };
                let location = setup.index_location();
                measure(&location, day.since_ms, inputs).map_err(classify)
            }
            Err(error) => Err(RefreshFailure::Other(format!("{error:#}"))),
        };
        finish(rt, day.date, result);
    }
    if !ceiling_set(lanes) && lanes.refill_max_usage_percent > 0 {
        let runtime = Rc::clone(rt);
        crate::slow_step::spawn_named("refill_spend_refresh_loop", async move {
            loop {
                let half = runtime
                    .settings()
                    .get::<LanesSettings>()
                    .daily_spend_refresh_secs
                    / 2;
                tokio::time::sleep(Duration::from_secs(half.max(1))).await;
                if let Err(error) = refresh_daily_spend(&runtime) {
                    eprintln!("frank-daemon: daily spend refresh: {error:#}");
                }
            }
        });
    }
    Ok(())
}

/// Start a refresh of the day's spend now, whatever the reading's age, when a daily ceiling or
/// the usage climb cap is set and `metrics.enabled` is on. The daemon timer calls it every half
/// of `lanes.dailySpendRefreshSecs`, so the reading is never older than the window at a refusal;
/// one refresh runs at a time.
pub fn refresh_daily_spend(rt: &Rc<LaneRuntime>) -> anyhow::Result<()> {
    let lanes = rt.settings().get::<LanesSettings>();
    if !spend_measured(lanes) || !rt.settings().get::<MetricsSettings>().enabled {
        return Ok(());
    }
    refresh(rt, &LocalDay::of(Local::now())?);
    Ok(())
}

/// The budget the next refill lane gets under the day's spend and usage climb caps. `Ok(None)`
/// when a cap has tripped, or the day's spend is not measured yet (a refresh is started): a
/// tripped cap logs the pause and a one-shot timer re-runs the pool at the next local midnight.
/// All three caps 0 measure nothing and give the default budget.
pub(super) fn spend_budget(
    rt: &Rc<LaneRuntime>,
    lanes: &LanesSettings,
) -> anyhow::Result<Option<Budget>> {
    let usd_capped = lanes.refill_max_usd > 0.0;
    let token_capped = lanes.refill_max_tokens > 0;
    let usage_capped = lanes.refill_max_usage_percent > 0;
    if !usd_capped && !token_capped && !usage_capped {
        return Ok(Some(Budget::default()));
    }
    // The spend is read from the metrics index, so a capped window with metrics off cannot be
    // measured: fail closed rather than launch unbounded.
    if !rt.settings().get::<MetricsSettings>().enabled {
        anyhow::bail!(
            "metrics.enabled is false, so the day's spend cannot be measured against the cap"
        );
    }
    let now = Local::now();
    let day = LocalDay::of(now)?;
    if rt.refill_pause_day().get() == Some(day.date) {
        // A retry timer may be pending from a settle that held for room, which shares the flag
        // with the midnight timer, so the midnight arm must be re-asserted here.
        rt.refill_verdict()
            .replace(Some(Err("spend paused".to_owned())));
        arm(rt, (day.next_midnight - now).to_std().unwrap_or_default());
        return Ok(None);
    }
    // A pause from an earlier day is over: the day rolled.
    rt.refill_pause_day().set(None);
    let Some(spend) = cached_day_spend(rt, lanes, &day, false)? else {
        // The read is in flight and no midnight timer covers it: retry in a moment.
        arm(rt, retry_delay(lanes));
        return Ok(None);
    };
    let usd_cap = usd_cap_nano(lanes);
    let usd_tripped = usd_capped && spend.cost_nano.is_some_and(|spent| spent >= usd_cap);
    let tokens_tripped = token_capped && spend.tokens >= lanes.refill_max_tokens;
    let usage_tripped = usage_capped
        && spend
            .usage_climb
            .is_some_and(|climb| climb >= f64::from(lanes.refill_max_usage_percent));
    if usd_tripped || tokens_tripped || usage_tripped {
        let usd = match spend.cost_nano {
            Some(spent) => format!("${:.4} of ${}", spent as f64 / 1e9, lanes.refill_max_usd),
            None => "no priced calls (USD cap not enforced)".to_owned(),
        };
        let usage = if usage_tripped {
            format!(
                "; lanes.refillMaxUsagePercent: highest usage window climbed {:.1} of {} points since local midnight",
                spend.usage_climb.unwrap_or(0.0),
                lanes.refill_max_usage_percent
            )
        } else {
            String::new()
        };
        eprintln!(
            "frank-daemon: refill paused: spend since local midnight {usd} and {} of {} tokens{}; resumes at the next local midnight",
            spend.tokens, lanes.refill_max_tokens, usage
        );
        rt.refill_pause_day().set(Some(day.date));
        rt.refill_verdict()
            .replace(Some(Err("spend paused".to_owned())));
        arm(rt, (day.next_midnight - now).to_std().unwrap_or_default());
        return Ok(None);
    }
    // Unknown spend counts as zero: a window with no priced call yet still gets the whole cap.
    let max_usd_micros =
        usd_capped.then(|| ((usd_cap - spend.cost_nano.unwrap_or(0)) / 1000).max(1) as u64);
    Ok(Some(Budget {
        max_usd_micros,
        ..Budget::default()
    }))
}

/// The local day's start and the local midnight that ends it.
pub(crate) struct LocalDay {
    pub(crate) date: NaiveDate,
    pub(crate) since_ms: i64,
    next_midnight: DateTime<Local>,
}

impl LocalDay {
    pub(crate) fn of(now: DateTime<Local>) -> anyhow::Result<Self> {
        let today = now.date_naive();
        let tomorrow = today.succ_opt().context("no day after today")?;
        Ok(Self {
            date: today,
            since_ms: local_midnight(today)?.timestamp_millis(),
            next_midnight: local_midnight(tomorrow)?,
        })
    }
}

fn local_midnight(day: NaiveDate) -> anyhow::Result<DateTime<Local>> {
    local_midnight_in(&Local, day)
}

/// The midnight that starts `day` in `tz`. Errors when the zone has no midnight that day.
fn local_midnight_in<Tz: TimeZone>(tz: &Tz, day: NaiveDate) -> anyhow::Result<DateTime<Tz>> {
    // A zone that steps forward at midnight has no 00:00 on that day; the day starts at the first
    // hour that exists.
    (0..24)
        .filter_map(|hour| day.and_hms_opt(hour, 0, 0))
        .find_map(|naive| tz.from_local_datetime(&naive).earliest())
        .with_context(|| format!("no local midnight on {day}"))
}

/// The USD cap in nano-USD, from `lanes.refillMaxUsd` dollars.
fn usd_cap_nano(lanes: &LanesSettings) -> i64 {
    (lanes.refill_max_usd * 1e9) as i64
}

/// Catch-up inputs for a read that must create and catch up a missing metrics index.
struct MeasureInputs {
    root: PathBuf,
    parts: frank_archive::index::Parts,
    backfill_bytes: u64,
}

/// The day's spend since `since_ms`: cost is the day's metered split minus the ChatGPT plan-login
/// provider's calls it counts (those calls gained a list price in this unit); tokens from the
/// running total (`plan_value::day_totals`), so they do not grow with the day's calls. An existing index is
/// opened read-only so this read never takes its write lock; one without the running total's
/// triggers is opened writable once to build them, and a missing one (a fresh agent dir) is
/// created and caught up here. Reading the index is file IO, so this runs only on a blocking
/// thread, from `refresh`.
fn measure(
    location: &frank_archive::index::Location,
    since_ms: i64,
    inputs: MeasureInputs,
) -> anyhow::Result<DaySpend> {
    let conn = match location.open_read_only()? {
        Some(frank_archive::index::Store { conn, .. }) if plan_value::day_spend_ready(&conn)? => {
            conn
        }
        found => {
            let frank_archive::index::Store { conn, notes } = location.open()?;
            for note in notes {
                eprintln!("frank-daemon: daily spend: {note}");
            }
            if found.is_none() {
                metrics::ensure_generation(&conn)?;
                let caught_up = frank_archive::index::catch_up(
                    &conn,
                    &inputs.root,
                    inputs.parts,
                    Utc::now().timestamp_millis(),
                    inputs.backfill_bytes,
                )?;
                for warning in caught_up.warnings {
                    eprintln!("frank-daemon: daily spend: skipping {warning}");
                }
            }
            plan_value::ensure_day_spend(&conn)?;
            conn
        }
    };
    let now_ms = Utc::now().timestamp_millis();
    let totals = plan_value::day_totals(&conn, since_ms, now_ms)?;
    let usage_climb = quota::window_climb(&conn, since_ms)?
        .iter()
        .filter_map(|window| window.climb)
        .reduce(f64::max);
    let chatgpt = plan_value::chatgpt_metered_cost_nano(&conn, since_ms, now_ms)?;
    Ok(DaySpend {
        cost_nano: totals.priced.then_some(totals.split.metered_cost_nano.saturating_sub(chatgpt)),
        tokens: totals.tokens,
        usage_climb,
    })
}

/// Which daily ceiling a day's spend has reached. `Warn` and `Over` name the `lanes` key that
/// tripped, so the caller's message can name it.
pub(crate) enum DailyVerdict {
    Under,
    /// A ceiling is set but `metrics.enabled` is false, so the day's spend cannot be measured.
    Unmeasured,
    Warn {
        key: &'static str,
        percent: u64,
    },
    Over {
        key: &'static str,
        spent: String,
        cap: String,
    },
}

/// The day's spend against `lanes.dailyMaxUsd` and `lanes.dailyMaxTokens`; a cap of 0 is off. USD
/// is checked first. When both trip, the more severe verdict wins. Unknown cost counts as zero.
/// `spend` is `None` only when `metrics_on` is false, and then nothing was read.
pub(crate) fn daily_verdict(
    metrics_on: bool,
    spend: Option<&DaySpend>,
    usd_cap: f64,
    token_cap: u64,
    warn_percent: u64,
) -> DailyVerdict {
    let spend = match (metrics_on, spend) {
        (true, Some(spend)) => spend,
        _ => return DailyVerdict::Unmeasured,
    };
    let usd = (usd_cap > 0.0).then(|| {
        let spent = match spend.cost_nano {
            Some(nano) => format!("${:.4}", nano as f64 / 1e9),
            None => "$0.0000 (no priced calls today, counted as zero)".to_owned(),
        };
        tier(
            usd_percent(spend.cost_nano, usd_cap),
            warn_percent,
            "lanes.dailyMaxUsd",
            spent,
            format!("${usd_cap}"),
        )
    });
    let tokens = (token_cap > 0).then(|| {
        tier(
            token_percent(spend.tokens, token_cap),
            warn_percent,
            "lanes.dailyMaxTokens",
            format!("{} tokens", spend.tokens),
            format!("{token_cap} tokens"),
        )
    });
    match (usd, tokens) {
        (Some(usd), Some(tokens)) => {
            // The more severe tier names the key; within one tier the higher percent names it, the
            // same ceiling `frank status` prints, and a tie names dollars.
            let tokens_bind = severity(&tokens) > severity(&usd)
                || (severity(&tokens) == severity(&usd)
                    && token_percent(spend.tokens, token_cap)
                        > usd_percent(spend.cost_nano, usd_cap));
            if tokens_bind { tokens } else { usd }
        }
        (Some(usd), None) => usd,
        (None, Some(tokens)) => tokens,
        (None, None) => DailyVerdict::Under,
    }
}

fn tier(
    percent: u64,
    warn_percent: u64,
    key: &'static str,
    spent: String,
    cap: String,
) -> DailyVerdict {
    if percent >= 100 {
        DailyVerdict::Over { key, spent, cap }
    } else if percent >= warn_percent {
        DailyVerdict::Warn { key, percent }
    } else {
        DailyVerdict::Under
    }
}

fn severity(verdict: &DailyVerdict) -> u8 {
    match verdict {
        DailyVerdict::Under => 0,
        DailyVerdict::Warn { .. } => 1,
        DailyVerdict::Over { .. } | DailyVerdict::Unmeasured => 2,
    }
}

/// Spend as a floor percent of the USD cap, in whole nano-USD so a spend equal to the cap is 100.
fn usd_percent(cost_nano: Option<i64>, usd_cap: f64) -> u64 {
    let spent = cost_nano.unwrap_or(0).max(0) as u64;
    spent * 100 / ((usd_cap * 1e9) as u64).max(1)
}

fn token_percent(tokens: u64, token_cap: u64) -> u64 {
    tokens * 100 / token_cap
}

/// The `frank status` view of the day's spend against the daily ceilings, read from the cache.
/// `None` when no ceiling is set, or when the cache is cold or its last refresh failed with no
/// good same-day reading to reuse: a refresh logs a failure, and the status line shows nothing
/// until one succeeds. A metrics-index lock keeps showing the last good same-day reading, and a
/// stale reading is shown while a refresh runs. With `metrics.enabled` false it names that, with
/// zero figures and percents, and reads nothing.
pub(crate) fn daily_spend_view(rt: &Rc<LaneRuntime>) -> Option<DailySpend> {
    let lanes = rt.settings().get::<LanesSettings>();
    if !ceiling_set(lanes) {
        return None;
    }
    let metrics_enabled = rt.settings().get::<MetricsSettings>().enabled;
    if !metrics_enabled {
        return Some(DailySpend {
            spent_usd: 0.0,
            cap_usd: lanes.daily_max_usd,
            spent_tokens: 0,
            token_cap: lanes.daily_max_tokens,
            usd_percent: 0,
            token_percent: 0,
            metrics_enabled,
        });
    }
    let day = match LocalDay::of(Local::now()) {
        Ok(day) => day,
        Err(error) => {
            eprintln!("frank-daemon: daily spend: {error:#}");
            return None;
        }
    };
    let spend = match cached_day_spend(rt, lanes, &day, false) {
        Ok(Some(spend)) => spend,
        // A failed refresh was logged when it finished.
        Ok(None) | Err(_) => return None,
    };
    Some(DailySpend {
        spent_usd: spend.cost_nano.unwrap_or(0) as f64 / 1e9,
        cap_usd: lanes.daily_max_usd,
        spent_tokens: spend.tokens,
        token_cap: lanes.daily_max_tokens,
        usd_percent: if lanes.daily_max_usd > 0.0 {
            usd_percent(spend.cost_nano, lanes.daily_max_usd)
        } else {
            0
        },
        token_percent: if lanes.daily_max_tokens > 0 {
            token_percent(spend.tokens, lanes.daily_max_tokens)
        } else {
            0
        },
        metrics_enabled,
    })
}

