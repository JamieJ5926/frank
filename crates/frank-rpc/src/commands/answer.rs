use frank_types::Answer;
use serde::{Deserialize, Serialize};

/// Answers the `ServerMsg::Ask` numbered `ask`. Answers `Ok` when that ask is still waiting.
/// `session` names the session whose ask it is, by id, unique id prefix or title. A connection
/// bound to a session may leave it out. An unbound one that leaves it out answers the ask of
/// that number when exactly one session has it waiting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnswerOp {
    pub ask: u64,
    pub answers: Vec<Answer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}
