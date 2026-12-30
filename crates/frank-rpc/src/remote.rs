//! What this daemon knows about a lane that runs on another machine: which machine and which lane
//! there, and whether the link to it answers. The link is one enum, so a lane is never "failed"
//! and "unreachable" at once, and a poll that cannot reach the machine moves the link and nothing
//! else. The lane's own state is whatever the machine last reported.
//!
//! The rules: never fall back to local, retry every 30 s, inspect remote state before retrying a
//! mutation, and reattach then refetch. The backoff 1, 2, 4, 8 is old Frank's `forward.rs`.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Longest wait between two probes of a machine that does not answer.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// How often a reachable machine is asked for its lane.
pub const POLL: Duration = Duration::from_secs(1);

/// Whether the machine hosting a lane answers. Times are Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RemoteLink {
    /// The machine has not confirmed the spawn yet: no probe has answered, so nothing says the lane
    /// runs there.
    Pending,
    /// The last probe was answered.
    Live,
    /// Probes fail. The lane may still run on the machine, so nothing about it is concluded.
    #[serde(rename_all = "camelCase")]
    Unreachable {
        since_ms: u64,
        attempt: u32,
        retry_at_ms: u64,
        last_error: String,
    },
    /// The grace ran out. The lane is failed here, still running there as far as anyone knows, and
    /// the probe goes on at the slowest rate so a late answer is seen.
    #[serde(rename_all = "camelCase")]
    Lost { at_ms: u64 },
}

/// What one probe of the machine came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    Answered,
    Failed(String),
}

/// The wait before probe number `attempt` (1 for the first retry): 1 s, doubling to 30 s.
pub fn backoff(attempt: u32) -> Duration {
    let secs = 1u64
        .checked_shl(attempt.saturating_sub(1))
        .unwrap_or(u64::MAX);
    Duration::from_secs(secs).min(MAX_BACKOFF)
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl RemoteLink {
    /// The link after `probe` at `now_ms`, with `grace` as the longest unreachable stretch.
    pub fn after(&self, probe: &Probe, now_ms: u64, grace: Duration) -> Self {
        match (self, probe) {
            (Self::Lost { .. }, _) => self.clone(),
            (_, Probe::Answered) => Self::Live,
            (Self::Live | Self::Pending, Probe::Failed(error)) => Self::Unreachable {
                since_ms: now_ms,
                attempt: 1,
                retry_at_ms: now_ms.saturating_add(millis(backoff(1))),
                last_error: error.clone(),
            },
            (
                Self::Unreachable {
                    since_ms, attempt, ..
                },
                Probe::Failed(error),
            ) => {
                if now_ms.saturating_sub(*since_ms) >= millis(grace) {
                    return Self::Lost { at_ms: now_ms };
                }
                let attempt = attempt.saturating_add(1);
                Self::Unreachable {
                    since_ms: *since_ms,
                    attempt,
                    retry_at_ms: now_ms.saturating_add(millis(backoff(attempt))),
                    last_error: error.clone(),
                }
            }
        }
    }

    /// How long until the next probe: the poll period while live, the backoff while unreachable
    /// (cut short to land on the grace deadline), and the slowest backoff once lost.
    pub fn next_probe(&self, now_ms: u64, grace: Duration) -> Duration {
        match self {
            Self::Live | Self::Pending => POLL,
            Self::Unreachable {
                since_ms,
                retry_at_ms,
                ..
            } => {
                let deadline = since_ms.saturating_add(millis(grace));
                let at = (*retry_at_ms).min(deadline);
                Duration::from_millis(at.saturating_sub(now_ms))
            }
            Self::Lost { .. } => MAX_BACKOFF,
        }
    }

    pub fn is_lost(&self) -> bool {
        matches!(self, Self::Lost { .. })
    }
}

/// A result that arrived after the lane was written off as lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Late {
    /// The state the machine reports: `completed`, `failed`, `cancelled` or `budget`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub at_ms: u64,
    /// Why the lane failed, was cancelled or stopped at its budget as the machine reports it, and
    /// why its result could not be fetched when that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The wire view of a mirrored lane: where it runs and how the link to it stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteRow {
    pub machine: String,
    /// The lane's id on that machine. Absent until the machine has accepted the spawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// The commit the lane started from.
    pub base: String,
    /// The ref the lane's branch was fetched to here, once it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched: Option<String>,
    pub link: RemoteLink,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late: Option<Late>,
}
