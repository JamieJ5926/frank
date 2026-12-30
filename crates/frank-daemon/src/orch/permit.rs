//! Concurrency permits and pre-dispatch refusals for parent-linked lanes.
//!
//! Lifted from the donor `frank_orch::permit`: `parking_lot` becomes `std::sync::Mutex` and
//! admission never waits. This file owns admission and refusal vocabulary only;
//! roster shape lives in [`crate::orch::tree`], numeric clamping in [`crate::orch::budget`].

use std::sync::{Arc, Mutex, MutexGuard};

/// Reason a spawn wave could not be admitted on the concurrency leg.
///
/// Identity and depth refusals live with the roster (`crate::orch::tree`) and the
/// registry; this type reports concurrency-ceiling pressure only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnRefusal {
    /// The whole spawn wave cannot fit under the concurrency ceiling.
    ConcurrencyExhausted {
        /// Turns holding concurrency permits.
        running: usize,
        /// Concurrency ceiling.
        max_concurrency: usize,
    },
}

impl std::fmt::Display for SpawnRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnRefusal::ConcurrencyExhausted {
                running,
                max_concurrency,
            } => write!(
                f,
                "agent concurrency exhausted (running={running}, max={max_concurrency})"
            ),
        }
    }
}

impl std::error::Error for SpawnRefusal {}

#[derive(Debug)]
struct State {
    limit: usize,
    active: usize,
}

/// Race-safe, session-scoped concurrency ceiling that admits without waiting.
///
/// A zero limit is genuinely unlimited.
#[derive(Debug)]
pub struct PermitController {
    state: Mutex<State>,
}

fn refusal_from(state: &State) -> SpawnRefusal {
    SpawnRefusal::ConcurrencyExhausted {
        running: state.active,
        max_concurrency: state.limit,
    }
}

impl PermitController {
    /// New authority with an active-turn `limit`.
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State { limit, active: 0 }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Active-turn ceiling; zero means unlimited.
    pub fn limit(&self) -> usize {
        self.lock().limit
    }

    /// The ceiling later acquires are held to; zero means unlimited. Permits already out stay out.
    pub fn set_limit(&self, limit: usize) {
        self.lock().limit = limit;
    }

    /// Admit `units` without waiting: grants them if they fit under the
    /// ceiling, otherwise reports the refusal.
    pub fn try_acquire(self: &Arc<Self>, units: usize) -> Result<SpawnPermit, SpawnRefusal> {
        if units == 0 {
            return Err(refusal_from(&self.lock()));
        }
        let mut state = self.lock();
        if state.limit != 0 && units > state.limit {
            return Err(refusal_from(&state));
        }
        if state.limit == 0 || state.active.saturating_add(units) <= state.limit {
            state.active = state.active.saturating_add(units);
            return Ok(SpawnPermit {
                controller: Arc::clone(self),
                units,
            });
        }
        Err(refusal_from(&state))
    }
}

/// RAII reservation for active lane runs.
///
/// Dropping it releases every held unit.
#[must_use]
#[derive(Debug)]
pub struct SpawnPermit {
    controller: Arc<PermitController>,
    units: usize,
}

impl Drop for SpawnPermit {
    fn drop(&mut self) {
        let mut state = self.controller.lock();
        state.active = state.active.saturating_sub(self.units);
    }
}
