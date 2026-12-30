//! Ask records as one session entry carries them: one ask's state per `asks` entry, folded into the
//! chat's live ask list, and the goal round state an ask shares with `/goal`. `entries` re-exports
//! these types.

use super::goal::GoalRecord;
use serde::{Deserialize, Serialize};

/// Where an ask stands. Only `Open` and `Paused` asks the daemon may start a round of; `Done` and
/// `Blocked` are closed and leave the live list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskPhase {
    /// Work is left: a round follows when the chat is free.
    Open,
    /// The ask waits on the user's answer, posted to the inbox.
    Waiting,
    /// Rounds failed at the provider in a row: no round starts until the allowance is back or the
    /// user writes.
    Paused,
    /// Achieved and shown; closed.
    Done,
    /// Stopped without a change; closed.
    Blocked,
}

impl AskPhase {
    /// The lowercase word the notices, the Work tab and the portal show.
    pub fn name(self) -> &'static str {
        match self {
            AskPhase::Open => "open",
            AskPhase::Waiting => "waiting",
            AskPhase::Paused => "paused",
            AskPhase::Done => "done",
            AskPhase::Blocked => "blocked",
        }
    }

    /// Whether an ask in this phase is on the live list: not closed by a `done` or a stop.
    pub fn is_live(self) -> bool {
        matches!(self, AskPhase::Open | AskPhase::Waiting | AskPhase::Paused)
    }
}

/// The daemon's place in a standing chat's to-do list (the finish plan the chat keeps in its
/// to-do tool). `Some` on the one plan ask of a chat, which has no typed message of the user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanRecord {
    /// Fingerprint of the chat's to-do list and running work when last seen.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mark: String,
    /// The in-progress item the plan treats as actually running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed: Option<String>,
    /// Running work keys that claimed the in-progress item; the claim ends when none remain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claimed_by: Vec<String>,
    /// Running work keys seen at the last tick.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub work_keys: Vec<String>,
    /// The in-progress item content seen at the last tick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_progress: Option<String>,
    /// The plan round now running is a standstill round.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stalled: bool,
    /// The last finished plan round started work that is still running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spawned: bool,
    /// When `mark` last changed (unix ms): the standstill clock.
    #[serde(default)]
    pub since_ms: i64,
    /// The mark when the last plan round started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round_mark: Option<String>,
    /// The round number whose prompt is the newest plan prompt issued. Every turn that ends after
    /// that prompt belongs to this round: the newest valid hand-off block among them is its
    /// hand-off, and the round is counted once. Cleared when the round is refused or stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_round: Option<u32>,
    /// The last plan round ran a tool: there is a new result since it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub last_worked: bool,
    /// A standstill round has already named the stuck work for this mark.
    #[serde(default, skip_serializing_if = "is_false")]
    pub named: bool,
}

/// One ask of the chat. `goal.objective` is the text the user first typed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskRecord {
    pub id: String,
    pub phase: AskPhase,
    /// Front order: the newest `created_ms` runs first. A repeat or a later message about the ask
    /// raises it to the front.
    pub created_ms: i64,
    pub updated_ms: i64,
    /// Round state shared with /goal; `goal.objective` is the text the user first typed.
    pub goal: GoalRecord,
    /// `Some` on the chat's plan ask: daemon rounds through the chat's own to-do list, not a
    /// message the user typed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanRecord>,
    /// Later messages of the user that belong to this ask: a correction, an addition, an answer or a
    /// repeat. The round prompt shows them after the ask.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub updates: Vec<String>,
    /// How many times the user asked for this ask. A repeat raises it to the front and adds one; no
    /// second copy is made.
    #[serde(default)]
    pub times_asked: u32,
    /// Rounds in a row that failed at the provider. Three in a row pause the ask.
    #[serde(default)]
    pub failures: u32,
    /// A new typed message not yet placed: when its turn ends it joins the live ask it corrects,
    /// adds to or repeats, if any, instead of standing as a second one.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unplaced: bool,
    /// A typed message of the user waits for its turn to end, which settles the ask.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pending_turn: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Unix milliseconds before which the next round waits: set after a round that failed at the
    /// provider or a pause, cleared when a round runs or the user writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest_until_ms: Option<i64>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The chat's live asks, oldest first. The fold of the `asks` entries on the branch: an entry holds
/// one ask's state, the newest entry for an ask id is its state, and closed asks are left out. The
/// last element is the newest ask, the one that runs first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskList {
    pub asks: Vec<AskRecord>,
}

/// One `asks` entry: one ask's state after a change, with the entry's place in the tree. `list` is
/// the durable shape; the entry adds its id, parent and timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: String,
    pub ask: AskRecord,
}
