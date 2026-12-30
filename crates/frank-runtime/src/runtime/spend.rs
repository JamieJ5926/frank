use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;

use super::*;

/// The day-wide model spend cap, checked before every model request the chat marshals. The settings
/// and the index inputs are copied when the gate is built, so a settings reload reaches the next
/// request through the rebuilt `RouteStream`.
pub(crate) struct SpendGate {
    pub(crate) enabled: bool,
    pub(crate) daily_max_usd: f64,
    /// `metrics.enabled`. With the index off the day's spend cannot be measured.
    metrics_enabled: bool,
    /// The index file and views a read keeps up to date, as `refill::measure` reads them.
    location: frank_archive::index::Location,
    parts: frank_archive::index::Parts,
    root: PathBuf,
    backfill_bytes: u64,
    /// How old a warm reading of the day's spend may be before a request queues a background
    /// refresh; `spend.refreshSecs`.
    refresh: Duration,
}

impl SpendGate {
    /// Builds the gate from `setup`: the `[spend]` and `[metrics]` values, the index location and
    /// views, the sessions root the catch-up walks and its per-pass byte budget. An in-process
    /// lane chat's gate is built disabled: a lane is checked once at spawn against
    /// `lanes.dailyMaxUsd` (off by default), and a lane already running is not refused
    /// mid-flight by `spend.dailyMaxUsd`. This changed behaviour: on the base only
    /// `Chat::spend_gate` disabled a lane's gate, and a lane's first request came from
    /// `agent_for`, which checked it against `spend.dailyMaxUsd`. Whether a lane's requests
    /// should be checked mid-flight by that cap is the user's decision, still open.
    pub(crate) fn of(setup: &Setup, lane: bool) -> Result<Self> {
        let settings = &setup.loaded.settings;
        let spend = settings.get::<SpendSettings>();
        Ok(Self {
            enabled: spend.enabled && !lane,
            daily_max_usd: spend.daily_max_usd,
            metrics_enabled: settings.get::<MetricsSettings>().enabled,
            location: setup.index_location(),
            parts: setup.index_parts(),
            root: setup.sessions_root(None)?,
            backfill_bytes: settings
                .get::<SessionSearchSettings>()
                .backfill_bytes_per_pass,
            refresh: Duration::from_secs(spend.refresh_secs.max(1)),
        })
    }

    /// The line to refuse the request with, or `None` when the request may go out. The day's spend is
    /// the metrics rollup since UTC midnight, read the way `frank usage` reads it: the index brought
    /// up to date, then the totals over the window.
    pub(crate) async fn refusal(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        if !self.metrics_enabled {
            return Some(
                "Daily spend cap reached: today's spend cannot be measured because the metrics index is off, so this request was not sent. Set `metrics.enabled = true` or set `spend.enabled = false` to spend.".to_owned(),
            );
        }
        let spend_nano = match self.read_spend_nano().await {
            Ok(spend_nano) => spend_nano,
            Err(error) => {
                return Some(format!(
                    "Daily spend cap could not be checked because today's spend could not be read ({error}), so this request was not sent. Fix the metrics index or set `spend.enabled = false` to spend."
                ));
            }
        };
        let cap_nano = (self.daily_max_usd * 1e9) as i64;
        if spend_nano < cap_nano {
            return None;
        }
        Some(format!(
            "Daily spend cap reached: today's model spend is ${:.2} of its ${:.2} `spend.dailyMaxUsd` cap, so this request was not sent. Raise `spend.dailyMaxUsd` or set `spend.enabled = false` to spend more.",
            spend_nano as f64 / 1e9,
            self.daily_max_usd
        ))
    }

    /// The day's spend since UTC midnight, in nano-USD, from completed calls only. A fresh warm
    /// reading is used as it is; a stale one is compared as it is while a background refresh runs;
    /// a day with no reading is read on the writer thread before the request goes out.
    async fn read_spend_nano(&self) -> Result<i64> {
        let now_ms = Utc::now().timestamp_millis();
        let path = self.location.path()?;
        match frank_archive::index::day_spend_hit(&path, now_ms, self.refresh) {
            frank_archive::index::DaySpendHit::Fresh(spend_nano) => Ok(spend_nano),
            frank_archive::index::DaySpendHit::Stale(spend_nano) => {
                frank_archive::index::refresh_day_spend(
                    &self.location,
                    &self.root,
                    self.parts,
                    self.backfill_bytes,
                );
                Ok(spend_nano)
            }
            frank_archive::index::DaySpendHit::Miss => {
                // The index work that makes the reading current runs in `index::day_spend_today`.
                frank_archive::index::day_spend_today(
                    &self.location,
                    &self.root,
                    self.parts,
                    self.backfill_bytes,
                    self.refresh,
                )
                .await
            }
        }
    }
}

impl Chat {
    /// The gate this chat's next model request and its side calls check.
    pub(crate) fn spend_gate(&self) -> Result<SpendGate> {
        SpendGate::of(&self.shared.generation().setup, self.lane.is_some())
    }
}
