//! The state of a prewalk pass: a run that starts on the `prewalk.model` and hands over to the
//! seat's own model. It is kept in the session, so a killed and resumed run knows the seat.

use serde::{Deserialize, Serialize};

/// Where the session's one prewalk pass stands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum PrewalkPass {
    /// No pass has run in this session.
    #[default]
    Off,
    /// The prewalk model is replying in the seat's place.
    Walking {
        /// The model to hand over to, as `provider/id`.
        seat: String,
        /// The seat's thinking level name.
        seat_thinking: String,
        /// The model replies the pass has used.
        calls: u64,
    },
    /// The pass is over.
    HandedOver {
        /// What ended it.
        reason: HandOver,
    },
}

/// Why a prewalk pass ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HandOver {
    /// A call of a tool in `prewalk.switchOn` succeeded.
    Edit,
    /// The pass reached `prewalk.maxCalls` model replies.
    Cap,
    /// The user picked a model during the pass.
    Picked,
    /// The session was reopened without `--prewalk`.
    Resumed,
}

impl HandOver {
    /// The reason's name, as the session file spells it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Cap => "cap",
            Self::Picked => "picked",
            Self::Resumed => "resumed",
        }
    }
}
