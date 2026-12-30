#[derive(Debug, Clone, serde::Serialize)]
pub struct OrchestratedAgentSnapshot {
    pub lane: String,
    pub parent: Option<String>,
    /// The chat session this row is a direct child of. Such a row has no `parent`, and the Agents tab
    /// groups it under `This chat`. None for every other row.
    pub session_id: Option<String>,
    pub seat: Option<String>,
    pub model: Option<String>,
    /// The mark of the step a running lane is on, drawn before its model. None for a lane that does not step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    pub state: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    pub dispatched_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The child's final run time in ms, from the daemon feed's `durationMs`, once it has settled.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// When the lane last showed activity (its last event, open model request chunk or send). None when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<chrono::DateTime<chrono::Utc>>,
    pub action: Option<String>,
    /// The lane's last tool call as drawn under its row: `name arg`, set by frank-chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool: Option<String>,
    /// The assistant text of the message this lane is streaming now; empty when no message is in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub section: frank_types::AgentSection,
    #[serde(default)]
    pub error: Option<String>,
    pub revivable: bool,
    /// The playbook the lane's brief named, without `.md`.
    #[serde(default)]
    pub playbook: Option<String>,
    /// The machine the lane runs on, `local` for this machine. None when unknown.
    pub machine: Option<String>,
    /// The project the lane works in, from the daemon feed. None when unknown.
    #[serde(default)]
    pub project: Option<String>,
    /// The cwd the lane's session started in, from the daemon feed. None when unknown.
    #[serde(default)]
    pub session_cwd: Option<String>,
}
