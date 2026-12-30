use serde::Deserialize;

/// The `[tui.agents]` section: what the Agents tab's cancel key says. `{id}` is the label the row
/// shows, `{lane}` the daemon lane it runs on, `{key}` the key bound to `app.chat.agentCancel`,
/// `{error}` the daemon's refusal and `{state}` the word a settled row shows.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentsText {
    /// Asked when the key lands on a running child. Takes `{id}`, `{lane}` and `{key}`.
    pub cancel_confirm: String,
    /// Reported once the daemon has cancelled the lane. Takes `{id}` and `{lane}`.
    pub cancelled: String,
    /// Reported when the daemon refused the cancel or could not be reached. Takes `{id}`,
    /// `{lane}` and `{error}`.
    pub cancel_failed: String,
    /// Reported for a running child whose lane has not spawned. Takes `{id}`.
    pub cancel_no_lane: String,
    /// Reported for a child that already settled. Takes `{id}` and `{state}`.
    pub cancel_settled: String,
    /// The bottom key-hint row the Agents tab draws. Catalog text, not a setting.
    pub key_hint: String,
    /// The hint `frank panel` draws, because that host binds no `x`. Catalog text, not a setting.
    pub key_hint_panel: String,
}
