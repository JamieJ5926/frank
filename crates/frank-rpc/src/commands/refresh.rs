use serde::{Deserialize, Serialize};

/// Tells the attached chats of the targeted sessions to restart onto the installed build. `session`
/// names one session; without it, `all` or `check` targets every session. With `check` nothing is
/// sent: the reply only lists the builds the attached chats reported. Answered by
/// `ServerMsg::RefreshReport`, and each targeted chat gets `ServerMsg::RefreshBuild`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Refresh {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub check: bool,
}
