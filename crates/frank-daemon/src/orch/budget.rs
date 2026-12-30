//! Per-lane budgets, clamped so a child never receives more than its ancestors have left.

use std::time::Duration;

/// Caps for one lane. `None` on an axis means that axis is unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Budget {
    pub max_requests: Option<u64>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub max_usd_micros: Option<u64>,
    pub max_wall: Option<Duration>,
    /// Percent, 1 to 100, of the account's highest active usage window from the last poll.
    pub max_account_usage: Option<u32>,
}

/// What an ancestor still allows, per axis.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BudgetRemainder {
    pub requests: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub usd_micros: Option<u64>,
    pub wall: Option<Duration>,
    pub account_usage: Option<u32>,
}

impl Budget {
    /// Clamp every requested axis to what `parent` has left.
    pub fn clamped_to(self, parent: BudgetRemainder) -> Self {
        Self {
            max_requests: clamp(self.max_requests, parent.requests),
            max_input_tokens: clamp(self.max_input_tokens, parent.input_tokens),
            max_output_tokens: clamp(self.max_output_tokens, parent.output_tokens),
            max_usd_micros: clamp(self.max_usd_micros, parent.usd_micros),
            max_wall: match (self.max_wall, parent.wall) {
                (Some(child), Some(parent)) => Some(child.min(parent)),
                (None, value) | (value, None) => value,
            },
            max_account_usage: clamp(self.max_account_usage, parent.account_usage),
        }
    }
}

fn clamp<T: Ord>(child: Option<T>, parent: Option<T>) -> Option<T> {
    match (child, parent) {
        (Some(child), Some(parent)) => Some(child.min(parent)),
        (None, value) | (value, None) => value,
    }
}
