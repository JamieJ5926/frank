//! The `last exit` row of `frank doctor`: the daemon's own exit history from `restarts.tsv` and
//! the `daemon.log` tail. Information, so the row never fails; it tells an operator whether the
//! daemon last stopped on request, reloaded, or crashed, and how many loop lags over 10 s the log
//! holds in the last 24 hours.

use std::path::Path;

use frank_daemon_control::exit_history;

use crate::doctor::Check;

/// One row from [`exit_history::summary`]: the last exit, the 24-hour counts and the loop lags.
pub(crate) fn check(dir: &Path) -> Check {
    let summary = exit_history::summary(dir);
    let last = match &summary.last {
        Some(exit) => format!("{} at {}: {}", exit.kind.label(), exit.time, exit.reason),
        None => "unknown (no exit recorded)".to_owned(),
    };
    let lag = if summary.lag_over_10s_24h == 0 {
        "0".to_owned()
    } else {
        format!(
            "{} (max {} ms)",
            summary.lag_over_10s_24h, summary.lag_max_ms_24h
        )
    };
    Check::pass(
        "last exit",
        format!(
            "{last}; 24 h: installs/reloads {}, stops {}, crashes {}; loop lag > 10 s: {lag}",
            summary.reloads_24h, summary.stops_24h, summary.crashes_24h
        ),
    )
}
