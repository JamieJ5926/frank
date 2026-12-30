//! Watching the daemon's work settle during a drain.
//!
//! A stop's drain refuses new turns and lanes, cancels the lanes already admitted, and then waits for
//! the running turns. This is that wait: it reads the running-turn count until it reaches zero or the
//! deadline passes. A lane is not waited on, because a lane is a model loop that can run for as long
//! as its provider holds the call, so a stop that waited on it held for the whole drain budget. A
//! reload's drain cancels nothing and waits only until each running turn has finished or parked before
//! its next model request: its handover cuts the parked turns, and lists the running lanes, and the new
//! image resumes each, so it does not wait on lanes either.
//!
//! Source: old Frank `crates/frank_daemon/src/registry/stop_observe.rs` at b134a9536 for the
//! started/dropped observation a settle wait was built on. Reshaped: the daemon's own in-flight
//! count already is that observation, so the slot registry and its guards are dropped.

use std::time::{Duration, Instant};

use super::Registry;

/// How often the wait reads the in-flight count.
pub(super) const POLL: Duration = Duration::from_millis(50);

/// What a drain's wait found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// Nothing the drain counts is left.
    Settled,
    /// Work was still running when the drain's budget ran out.
    TimedOut { turns: usize, lanes: usize },
}

/// Wait, for at most `cap`, for the running turns to finish (a stop's drain). Lanes are not counted.
pub(super) async fn watch_turns(registry: &Registry, cap: Duration) -> Settled {
    watch_counted(registry, cap, Registry::running_turns).await
}

pub(super) async fn watch_counted(
    registry: &Registry,
    cap: Duration,
    counted: fn(&Registry) -> usize,
) -> Settled {
    let until = Instant::now() + cap;
    loop {
        if counted(registry) == 0 {
            return Settled::Settled;
        }
        if Instant::now() >= until {
            return Settled::TimedOut {
                turns: registry.running_turns(),
                lanes: registry.lanes_in_flight(),
            };
        }
        tokio::time::sleep(POLL).await;
    }
}
