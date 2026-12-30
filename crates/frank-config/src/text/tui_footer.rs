use serde::Deserialize;

/// The `[tui.footer]` section: the templates and affixes the footer draws its numbers with.
/// `{name}` marks are filled in by the footer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FooterText {
    pub model_level_format: String,
    pub profile_format: String,
    pub child_format: String,
    pub daemon_running_format: String,
    pub delegation_format: String,
    pub orchestrate_on: String,
    pub orchestrate_off: String,
    pub pool_format: String,
    /// `pool_format` for exactly one running lane. A file without it draws `pool_format` then.
    pub pool_format_one: Option<String>,
    pub pool_go: String,
    pub pool_hold_format: String,
    pub pool_unknown: String,
    pub activity_format: String,
    pub activity_count_format: String,
    pub activity_remote_format: String,
    pub activity_update_label: String,
    pub activity_gate_label: String,
    pub activity_build_label: String,
    pub activity_jobs_label: String,
    pub elapsed_seconds_format: String,
    pub elapsed_minutes_format: String,
    pub elapsed_hours_format: String,
    pub context_format: String,
    pub context_redesign_format: String,
    pub context_over_mark: String,
    pub kilo_suffix: String,
    pub mega_suffix: String,
    pub cost_prefix: String,
    pub millis_format: String,
    pub seconds_format: String,
}
