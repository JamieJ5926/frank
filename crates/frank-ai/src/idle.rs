//! The idle deadline on a provider read: a stream that goes quiet for longer than the budget fails
//! the reply instead of hanging it.
//!
//! The budget comes from the `httpIdleTimeoutMs` setting, not an environment variable.
//! A budget too large for the monotonic clock opens a window that never closes.
//!
//! The same type carries the budget for the reply's first token, from `firstTokenTimeoutMs`: a
//! request that shows no content within it is aborted, and the route falls to its next chain step.
//! That window is not restarted by a later chunk, because it is over once the first token arrives.

use std::time::Duration;

use anyhow::Result;
use frank_types::FailureCode;
use tokio::time::Instant;

/// How long a provider stream may go without bytes before its reply fails, and how long a request
/// may take to show its first token. Zero disables either one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleTimeout {
    budget_ms: u64,
    first_token_ms: u64,
    ping_multiplier: u32,
}

impl IdleTimeout {
    pub fn from_millis(ms: u64) -> Self {
        Self {
            budget_ms: ms,
            first_token_ms: 0,
            ping_multiplier: u32::MAX,
        }
    }

    /// The same idle budget, with the first-token budget `firstTokenTimeoutMs` gives it.
    #[must_use]
    pub fn with_first_token(mut self, ms: u64) -> Self {
        self.first_token_ms = ms;
        self
    }

    /// The same budget, with pings restarting the window only within `multiplier` idle budgets of
    /// the last real chunk, as `httpIdlePingMaxMultiplier` sets it.
    #[must_use]
    pub fn with_ping_multiplier(mut self, multiplier: u32) -> Self {
        self.ping_multiplier = multiplier;
        self
    }

    pub fn millis(&self) -> u64 {
        self.budget_ms
    }

    /// How long the reply may take to show its first token. Zero disables the deadline.
    pub fn first_token_millis(&self) -> u64 {
        self.first_token_ms
    }

    /// The window this budget opens for one stream. Disabled: a window that never expires.
    pub fn wait(&self) -> IdleWait {
        let deadline = match self.budget_ms {
            0 => None,
            ms => IdleDeadline::after(Duration::from_millis(ms)),
        };
        IdleWait {
            budget: *self,
            deadline,
            last_real: None,
        }
    }
}

/// The live window of one stream. Its deadline restarts on each chunk that carried bytes, and on a
/// keepalive only as `record_ping` allows.
pub struct IdleWait {
    budget: IdleTimeout,
    deadline: Option<IdleDeadline>,
    /// When the last chunk that was progress arrived; `None` before the first.
    last_real: Option<Instant>,
}

impl IdleWait {
    /// Time left before the stream counts as idle, or `None` when the deadline is disabled.
    pub fn remaining(&self) -> Option<Duration> {
        self.deadline.as_ref().map(IdleDeadline::remaining)
    }

    /// Restarts the window. Call after a chunk, and only when it carried bytes: an empty chunk is
    /// not progress.
    pub fn record(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.last_real = Some(Instant::now());
        self.restart();
    }

    /// Call instead of `record` after a chunk that carried only keepalives. It restarts the window
    /// only after a real chunk, and only while that chunk is younger than the ping window, so a
    /// stalled stream that keeps pinging still ends.
    pub fn record_ping(&mut self) {
        let window = Duration::from_millis(self.budget.budget_ms)
            .saturating_mul(self.budget.ping_multiplier);
        if self.last_real.is_some_and(|last| last.elapsed() < window) {
            self.restart();
        }
    }

    fn restart(&mut self) {
        self.deadline = self.deadline.take().and_then(IdleDeadline::reset);
    }

    /// The error a reader reports once the window has run out.
    pub fn timeout(&self, model_id: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "model '{model_id}' {} for {} ms with no data; raise httpIdleTimeoutMs, or set it to 0 to disable the idle timeout",
            FailureCode::STREAM_IDLE,
            self.budget.millis()
        )
    }
}

/// Awaits one read, failing with the window's timeout error when the window runs out first.
pub async fn bounded<F: Future>(idle: &IdleWait, model_id: &str, read: F) -> Result<F::Output> {
    match idle.remaining() {
        Some(left) => tokio::time::timeout(left, read)
            .await
            .map_err(|_| idle.timeout(model_id)),
        None => Ok(read.await),
    }
}

/// The absolute instant a window closes at.
#[derive(Debug, Clone, Copy)]
struct IdleDeadline {
    at: Instant,
    budget: Duration,
}

impl IdleDeadline {
    /// `None` when the budget runs past the clock. No real stream gets that far, so such a window
    /// never closes.
    fn after(budget: Duration) -> Option<Self> {
        Some(Self {
            at: Instant::now().checked_add(budget)?,
            budget,
        })
    }

    fn remaining(&self) -> Duration {
        self.at.saturating_duration_since(Instant::now())
    }

    fn reset(self) -> Option<Self> {
        Self::after(self.budget)
    }
}
