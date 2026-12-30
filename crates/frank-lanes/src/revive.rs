use serde::{Deserialize, Serialize};

/// Who revived a lane. An `Operator` (`frank lane revive`) or a `Task` (the `write` tool's
/// `agent://<id>` on a finished child) revive has its source checked by the daemon before the lane
/// is admitted. An `Auto` revive is the daemon's own fallback and is gated by its fallback rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reviver {
    Auto,
    Operator,
    Task,
}

/// A revive: the settled lane `from` that the spawn continues, and who revived it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Revive {
    pub from: String,
    pub by: Reviver,
    /// Refuse the revive when `from`'s worktree is gone, rather than start from its branch tip.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_worktree: bool,
    /// The spawn's `model` is only the one `from` last ran on: neither the caller nor `from`'s own
    /// spawn named it, so it pins nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub carried_model: bool,
}

impl Revive {
    /// A revive of `from` by `by` that starts from the branch tip when the worktree is gone, and
    /// whose `model`, when the spawn has one, is a pin.
    pub fn new(from: String, by: Reviver) -> Self {
        Self {
            from,
            by,
            require_worktree: false,
            carried_model: false,
        }
    }
}
