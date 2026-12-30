use serde::{Deserialize, Serialize};

/// Lists the approval tickets a chat waits on, or answers one. The daemon reads its own journal for
/// the session the connection is bound to, or for `session` when named, so a chat on another machine
/// answers the call that runs there. Answered by `ServerMsg::Approvals` with the pending tickets after
/// the call, so a resolve returns the list it left.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Approvals {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub call: ApprovalsCall,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApprovalsCall {
    List,
    Resolve { ticket: String, approve: bool },
}

/// One pending approval ticket, as a chat shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRow {
    pub id: String,
    pub tool_name: String,
    pub args: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_session: Option<String>,
    /// The folder the held call runs in. Older rows have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The helper that asked for the call, for a helper lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester: Option<String>,
}
