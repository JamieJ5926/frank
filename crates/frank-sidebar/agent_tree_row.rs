use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use frank_types::AgentSection;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentTreeRow {
    pub lane: String,
    pub parent: Option<String>,
    pub seat: Option<String>,
    pub model: Option<String>,
    /// The mark of the step a running lane is on, drawn before its model. Absent on a lane that does not step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default)]
    pub section: AgentSection,
    pub state: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_age_s: Option<u64>,
    pub dispatched_at: Option<DateTime<Utc>>,
    /// The child's final run time in ms once it has settled; the Agents tab draws it in place of a live age.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// When the lane last showed activity, from the feed; absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<DateTime<Utc>>,
    pub action: Option<String>,
    /// The lane's last tool call as drawn under its row: `name arg`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    /// The assistant text of the message this lane is streaming now; empty when no message is in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default)]
    pub revivable: bool,
    /// The lane's one-line failure reason, `None` for a lane that has not failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The playbook the lane's brief named, without `.md`. Absent when the brief names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook: Option<String>,
    /// The machine the lane runs on, `local` for this machine. Absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// The project the lane works in. Absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The cwd the lane's session started in. Absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cwd: Option<String>,
}
