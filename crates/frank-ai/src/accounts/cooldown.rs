//! The cooling-window arithmetic: ending a window, extending a deadline and the quota ladder.

use super::{Cooldown, CooldownPolicy};

/// Ends a cooling window: the quota ladder restarts, and the holder's calls are not held any longer.
pub(super) fn clear_window(cooldown: &mut Cooldown) {
    cooldown.level = 0;
    cooldown.until = None;
    cooldown.holds.clear();
    cooldown.unstated_quota = false;
}

/// A deadline only moves later: a failure inside a live window extends it, never shortens it.
pub(super) fn extend(deadline: &mut Option<u64>, until: u64) {
    *deadline = Some(deadline.map_or(until, |existing| existing.max(until)));
}

/// Port of Go `nextQuotaCooldown`: `base * 2^level`, floored at `base`. Once the cooldown reaches
/// `max`, the level stops climbing.
pub(super) fn next_quota_cooldown(level: u32, policy: CooldownPolicy) -> (u64, u32) {
    let scaled = 1u64
        .checked_shl(level)
        .map_or(u64::MAX, |factor| policy.base_ms.saturating_mul(factor));
    let cooldown = scaled.max(policy.base_ms);
    if cooldown >= policy.max_ms {
        (policy.max_ms, level)
    } else {
        (cooldown, level + 1)
    }
}
