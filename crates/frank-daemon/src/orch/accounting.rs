//! Per-lane counters: dispatches, completions, errors, tokens, and cost.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The three counts one model reply bills: prompt tokens the provider had not cached, the reply's
/// own tokens, and prompt tokens it served from its cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenSplit {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
}

/// The totals of the legs a placed lane's mirror followed before its current peer lane. A revive the
/// machine starts on a provider failure is a new lane there, and the row's total is replaced with its
/// running total, so the mirror adds these legs back on every replace.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedTotals {
    pub tokens: u64,
    pub split: Option<TokenSplit>,
    /// Price of the legs before the current peer lane, in micros. Absent on a row an older daemon
    /// wrote, where it is zero.
    #[serde(default)]
    pub cost_micros: u64,
}

impl CarriedTotals {
    /// The total the row shows: these legs plus the current peer lane's own running total. A split
    /// stays known only when both sides know theirs.
    pub fn add(self, tokens: u64, split: Option<TokenSplit>) -> (u64, Option<TokenSplit>) {
        if self.tokens == 0 {
            return (tokens, split);
        }
        let split = match (self.split, split) {
            (Some(carried), Some(now)) => Some(TokenSplit {
                input: carried.input.saturating_add(now.input),
                output: carried.output.saturating_add(now.output),
                cached: carried.cached.saturating_add(now.cached),
            }),
            _ => None,
        };
        (self.tokens.saturating_add(tokens), split)
    }
}

impl TokenSplit {
    /// The split a row carries: all three counts, or none. A partial split would misstate the lane.
    pub fn from_counts(
        input: Option<u64>,
        output: Option<u64>,
        cached: Option<u64>,
    ) -> Option<TokenSplit> {
        Some(TokenSplit {
            input: input?,
            output: output?,
            cached: cached?,
        })
    }

    pub fn total(self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cached)
    }

    pub fn is_zero(self) -> bool {
        self == TokenSplit::default()
    }
}

/// What one lane spent since its last report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spend {
    pub tokens: u64,
    pub split: Option<TokenSplit>,
    pub cost_micros: Option<u64>,
}

impl Spend {
    pub fn is_empty(self) -> bool {
        self.tokens == 0 && self.split.is_none() && self.cost_micros.is_none()
    }
}

/// Counters for one lane. The three token splits are `None` until a reply that carries one is
/// recorded; a lane that only ever reported a total keeps them `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaneCounters {
    pub dispatched: u64,
    pub completed: u64,
    pub errors: u64,
    pub tokens: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub cost_micros: u64,
}

impl LaneCounters {
    fn add_assign(&mut self, other: LaneCounters) {
        self.dispatched = self.dispatched.saturating_add(other.dispatched);
        self.completed = self.completed.saturating_add(other.completed);
        self.errors = self.errors.saturating_add(other.errors);
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.input_tokens = add_opt(self.input_tokens, other.input_tokens);
        self.output_tokens = add_opt(self.output_tokens, other.output_tokens);
        self.cached_tokens = add_opt(self.cached_tokens, other.cached_tokens);
        self.cost_micros = self.cost_micros.saturating_add(other.cost_micros);
    }
}

/// Sum two optional counts: `None` only when both are `None`.
fn add_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
    }
}

/// Counters keyed by lane id.
#[derive(Debug, Default)]
pub struct Accounting {
    lanes: BTreeMap<String, LaneCounters>,
}

impl Accounting {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a zeroed entry for a lane if none exists.
    pub fn ensure(&mut self, lane: &str) {
        self.lanes.entry(lane.to_owned()).or_default();
    }

    /// Whether this process holds counters for the lane, whether it ran here or was loaded at start.
    pub fn knows(&self, lane: &str) -> bool {
        self.lanes.contains_key(lane)
    }

    fn counters_mut(&mut self, lane: &str) -> &mut LaneCounters {
        self.lanes.entry(lane.to_owned()).or_default()
    }

    pub fn record_dispatch(&mut self, lane: &str) {
        let counters = self.counters_mut(lane);
        counters.dispatched = counters.dispatched.saturating_add(1);
    }

    pub fn record_completion(&mut self, lane: &str) {
        let counters = self.counters_mut(lane);
        counters.completed = counters.completed.saturating_add(1);
    }

    pub fn record_error(&mut self, lane: &str) {
        let counters = self.counters_mut(lane);
        counters.errors = counters.errors.saturating_add(1);
    }

    pub fn record_tokens(&mut self, lane: &str, tokens: u64) {
        let counters = self.counters_mut(lane);
        counters.tokens = counters.tokens.saturating_add(tokens);
    }

    /// Record one spend: its total, its split when it carries one, and its price.
    pub fn record_spend(&mut self, lane: &str, spend: &Spend) {
        self.record_tokens(lane, spend.tokens);
        if let Some(split) = spend.split {
            self.fold_split(lane, split);
        }
        if let Some(cost) = spend.cost_micros {
            self.record_cost(lane, cost);
        }
    }

    /// Replace a lane's totals with a peer's running totals. A peer reports its whole count on every
    /// row, so the figure replaces the one an earlier row left; a split it does not report leaves
    /// the lane's split `None`.
    pub fn replace_totals(&mut self, lane: &str, tokens: u64, split: Option<TokenSplit>) {
        let counters = self.counters_mut(lane);
        counters.tokens = tokens;
        counters.input_tokens = split.map(|split| split.input);
        counters.output_tokens = split.map(|split| split.output);
        counters.cached_tokens = split.map(|split| split.cached);
    }

    /// Seed a lane from its durable row on load: its total, and its split when the row has one.
    pub fn record_restored(&mut self, lane: &str, tokens: u64, split: Option<TokenSplit>) {
        self.record_tokens(lane, tokens);
        if let Some(split) = split {
            self.fold_split(lane, split);
        }
    }

    fn fold_split(&mut self, lane: &str, split: TokenSplit) {
        let counters = self.counters_mut(lane);
        counters.input_tokens = add_opt(counters.input_tokens, Some(split.input));
        counters.output_tokens = add_opt(counters.output_tokens, Some(split.output));
        counters.cached_tokens = add_opt(counters.cached_tokens, Some(split.cached));
    }

    pub fn record_cost(&mut self, lane: &str, cost_micros: u64) {
        let counters = self.counters_mut(lane);
        counters.cost_micros = counters.cost_micros.saturating_add(cost_micros);
    }

    /// Replace a lane's price with a peer's running total, as [`Accounting::replace_totals`] replaces
    /// its tokens: the peer reports what it has spent so far, not a fresh spend.
    pub fn replace_cost(&mut self, lane: &str, cost_micros: u64) {
        let counters = self.counters_mut(lane);
        counters.cost_micros = cost_micros;
    }

    /// Counters for one lane; zeros for a lane never seen.
    pub fn get(&self, lane: &str) -> LaneCounters {
        self.lanes.get(lane).copied().unwrap_or_default()
    }

    /// Sum of every lane's counters.
    pub fn rollup(&self) -> LaneCounters {
        let mut total = LaneCounters::default();
        for counters in self.lanes.values() {
            total.add_assign(*counters);
        }
        total
    }
}
