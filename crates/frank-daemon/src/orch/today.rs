//! The lanes this daemon settled today: the `finished` and `failed` counts the panel's pool tally and
//! `frank status` show. The counted lanes are kept by id, so a publish reads two lengths and never scans
//! the archive, and only a lane that was counted can be taken back out. [`Orch::load`] seeds them once
//! from [`Orch::known_rows`], [`Orch::settle`] adds a lane, [`Orch::rearm`] and [`Orch::cancel_parked`]
//! take one back, and a settle on another local day starts them from none.

use std::borrow::Cow;
use std::collections::HashSet;
use std::time::SystemTime;

use chrono::{DateTime, Local, NaiveDate};

use super::registry::{Lane, LaneState};

/// The ids of the `Completed` and `Failed` lanes that settled on the local day `day`.
#[derive(Default)]
pub struct Today {
    /// `None` until the first count.
    day: Option<NaiveDate>,
    finished: HashSet<String>,
    failed: HashSet<String>,
}

fn day_of(at: SystemTime) -> NaiveDate {
    DateTime::<Local>::from(at).date_naive()
}

impl Today {
    /// The lanes counted as `state`, `None` for a state that is not counted.
    fn slot(&mut self, state: LaneState) -> Option<&mut HashSet<String>> {
        match state {
            LaneState::Completed => Some(&mut self.finished),
            LaneState::Failed => Some(&mut self.failed),
            _ => None,
        }
    }

    /// The counts of a freshly loaded daemon: every row that settled on the local day `now` falls on.
    pub fn seeded<'a>(rows: impl IntoIterator<Item = Cow<'a, Lane>>, now: SystemTime) -> Self {
        let day = day_of(now);
        let mut today = Self {
            day: Some(day),
            ..Self::default()
        };
        for row in rows {
            if row
                .settled_at
                .and_then(|secs| DateTime::from_timestamp(secs as i64, 0))
                .is_some_and(|at| at.with_timezone(&Local).date_naive() == day)
                && let Some(lanes) = today.slot(row.state)
            {
                lanes.insert(row.id.clone());
            }
        }
        today
    }

    /// Counts `lane`, which settled at `at` as `state`. Only `Completed` and `Failed` lanes count.
    pub fn settled(&mut self, lane: &str, state: LaneState, at: SystemTime) {
        let day = day_of(at);
        if self.day != Some(day) {
            *self = Self {
                day: Some(day),
                ..Self::default()
            };
        }
        if let Some(lanes) = self.slot(state) {
            lanes.insert(lane.to_owned());
        }
    }

    /// Takes `lane` back out of the counts: it runs again, or its failure became a cancel. A lane that is
    /// not counted, such as one that settled on an earlier day, changes nothing.
    pub fn take_back(&mut self, lane: &str) {
        self.finished.remove(lane);
        self.failed.remove(lane);
    }

    /// The `(finished, failed)` counts for the local day `now` falls on. Counts kept for another day are
    /// not today's, so they read as zero until a settle moves the counts to today.
    pub fn counts(&self, now: SystemTime) -> (usize, usize) {
        if self.day == Some(day_of(now)) {
            (self.finished.len(), self.failed.len())
        } else {
            (0, 0)
        }
    }
}
