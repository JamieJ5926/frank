//! Goal records as one session entry carries them: the phase a goal stands in, the handoff a round
//! reported, and the durable goal record. `entries` re-exports these types.

use serde::{Deserialize, Serialize};

/// Where a goal stands. Only `Active` starts another round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPhase {
    Active,
    /// A round's handoff reported the objective achieved.
    Done,
    /// The round bound was reached with the objective unfinished.
    LimitReached,
    /// A round ended without a handoff the schema accepts, so no further round started.
    InvalidHandoff,
    /// `/goal stop` or the user's own end of the goal.
    Stopped,
    /// A round's handoff named outside input the goal needs, so no further round started.
    Blocked,
    /// `goal.maxIdleRounds` rounds in a row started no work, so no further round started.
    Idle,
}

impl GoalPhase {
    /// The lowercase name the session entry, the footer and the notices show.
    pub fn name(self) -> &'static str {
        match self {
            GoalPhase::Active => "active",
            GoalPhase::Done => "done",
            GoalPhase::LimitReached => "limit reached",
            GoalPhase::InvalidHandoff => "invalid handoff",
            GoalPhase::Stopped => "stopped",
            GoalPhase::Blocked => "blocked",
            GoalPhase::Idle => "idle",
        }
    }

    /// Whether a round may start from this phase.
    pub fn is_active(self) -> bool {
        matches!(self, GoalPhase::Active)
    }
}

/// What one round reports back, and the only thing that lets the next round start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalHandoff {
    /// True only when the objective itself is achieved.
    pub done: bool,
    /// What the round achieved, in the model's words.
    pub summary: String,
    /// The next round's work, in order. Empty only when `done`.
    pub next_steps: Vec<String>,
    /// What shows the objective is finished. Required when `done`; a `done` without it is refused.
    #[serde(default)]
    pub evidence: Option<String>,
    /// The outside input the goal needs. Set with `done` false, it ends the goal as `Blocked`.
    #[serde(default)]
    pub blocked: Option<String>,
}

/// The durable shape of a goal, as one `goal` session entry carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalRecord {
    pub objective: String,
    pub round: u32,
    pub max_rounds: u32,
    pub max_turns: u32,
    /// Rounds in a row that did no work, so a resumed goal keeps its count.
    #[serde(default)]
    pub idle_rounds: u32,
    pub phase: GoalPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<GoalHandoff>,
    /// Why the goal stopped, for an `invalid_handoff` or a `stopped` phase. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}
