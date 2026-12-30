use serde::{Deserialize, Serialize};

use super::spawn_lane::SpawnLaneRequest;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Spec {
    #[serde(rename_all = "camelCase")]
    Interval { every_ms: u64 },
    #[serde(rename_all = "camelCase")]
    Cron { expression: String },
}

/// A plain command a schedule row runs off the daemon main loop, without an agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandSpec {
    /// Program and arguments, run directly (no shell).
    pub argv: Vec<String>,
    /// Absolute working folder the command runs in.
    pub cwd: String,
    /// Time limit in milliseconds; the process group is killed at it.
    pub timeout_ms: u64,
    /// Exit codes besides 0 that count as a successful run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ok_exit: Vec<i32>,
}

/// The last run of a command schedule row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResult {
    /// Exit code; None when a signal or the time limit ended it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether the time limit killed the run.
    #[serde(default)]
    pub timed_out: bool,
    /// Last lines of stdout and stderr, capped (last 65536 bytes).
    #[serde(default)]
    pub output: String,
    /// When the run ended, Unix milliseconds.
    pub at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    pub id: String,
    pub spec: Spec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<SpawnLaneRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandSpec>,
    pub next_due_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fired_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_lane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_result: Option<CommandResult>,
    /// Fires in a row whose start failed. A good fire clears it; a held or refused fire leaves it.
    #[serde(default)]
    pub consecutive_failures: u32,
    /// The first stored interval the daemon raised to its floor, `daemon.scheduleMinIntervalSecs`.
    /// `frank schedule list` shows the clamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clamped_from_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ScheduleAction {
    Add {
        id: Option<String>,
        spec: Spec,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spawn: Option<Box<SpawnLaneRequest>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<CommandSpec>,
    },
    List,
    Remove {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleCmd {
    pub action: ScheduleAction,
}
