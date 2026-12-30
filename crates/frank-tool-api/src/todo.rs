//! The todo phases and tasks a `todo` call sets, and the phase list a todo result carries in its
//! details. The session's live list and its sidecar file live with the session.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Abandoned,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoPhase {
    pub name: String,
    pub tasks: Vec<TodoItem>,
}

/// The phase list in a todo result's details, or `None` when it holds none.
pub fn phases_in(details: Option<&Value>) -> Option<Vec<TodoPhase>> {
    Vec::<TodoPhase>::deserialize(details?.get("phases")?).ok()
}
