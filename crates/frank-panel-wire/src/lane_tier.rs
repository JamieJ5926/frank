//! A lane's tier: what kind of lane it is, recorded from its seat and its parent at admission.

use frank_types::Delegation;
use serde::{Deserialize, Serialize};

/// A lane's tier, recorded when the lane is admitted: a lead orchestrates, a unit has no parent or
/// has a lead for one, and every other lane is a worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaneTier {
    Lead,
    Unit,
    #[default]
    Worker,
}

impl LaneTier {
    /// The wire name: `lead`, `unit` or `worker`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lead => "lead",
            Self::Unit => "unit",
            Self::Worker => "worker",
        }
    }

    /// The tier a name stands for, or `None` for a name off the ladder.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "lead" => Some(Self::Lead),
            "unit" => Some(Self::Unit),
            "worker" => Some(Self::Worker),
            _ => None,
        }
    }

    /// The tier of a lane whose seat has this `delegation` and whose parent has this tier: an `orchestrate`
    /// seat leads; a lane with no parent, or with a lead for its parent, is a unit; else a worker.
    pub fn of(delegation: Option<Delegation>, parent: Option<LaneTier>) -> Self {
        if delegation == Some(Delegation::Orchestrate) {
            return Self::Lead;
        }
        match parent {
            None | Some(Self::Lead) => Self::Unit,
            Some(Self::Unit | Self::Worker) => Self::Worker,
        }
    }
}
