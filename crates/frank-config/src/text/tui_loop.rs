use serde::Deserialize;

/// The `[tui.loop]` section: the footer status of an active `/loop`, the notices `/loop` reports and
/// the messages for input it refuses. `{every}`, `{runs}`, `{max}`, `{next}`, `{prompt}`, `{min}`
/// and `{duration}` are filled by the chat; each field names the ones it takes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LoopText {
    /// The footer's loop segment while a run cap is set. Takes `{every}`, `{runs}` and `{max}`.
    pub footer_label: String,
    /// The footer's loop segment with no run cap. Takes `{every}` and `{runs}`.
    pub footer_label_uncapped: String,
    /// Reported when a loop starts. Takes `{every}`.
    pub started_notice: String,
    /// Reported before `started_notice` when a loop replaces one already active. Takes `{every}`,
    /// the interval of the loop that was replaced.
    pub replaced_notice: String,
    /// The `/loop` status while a loop is active. Takes `{every}`, `{runs}`, `{next}` and
    /// `{prompt}`.
    pub status_notice: String,
    /// The `/loop` status while no loop is active.
    pub not_running_notice: String,
    /// Reported when `/loop stop` ends a loop. Takes `{runs}`.
    pub stopped_notice: String,
    /// Reported when a loop ends at its run cap. Takes `{max}`.
    pub ended_runs_notice: String,
    /// Reported when a loop ends at its duration cap. Takes `{duration}`.
    pub ended_duration_notice: String,
    /// The refusal for an interval that is not a number with units. Takes `{word}`.
    pub interval_invalid: String,
    /// The refusal for an interval under the bound. Takes `{min}`.
    pub interval_too_short: String,
    /// The refusal for an interval over the bound. Takes `{max}`.
    pub interval_too_long: String,
    /// The refusal for an interval with no prompt after it.
    pub prompt_missing: String,
    /// The refusal for a prompt that is itself a chat command.
    pub prompt_is_command: String,
}
