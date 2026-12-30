use serde::Deserialize;

/// The `[tui.goal]` section: the footer status of an active goal and the notices `/goal` reports.
/// `{objective}`, `{round}`, `{max}`, `{phase}`, `{rounds}`, `{summary}` and `{reason}` are filled by the chat;
/// each field names the ones it takes.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GoalText {
    /// The footer's goal segment. Takes `{round}`, `{max}` and `{phase}`.
    pub footer_label: String,
    /// Reported when a goal starts. Takes `{round}`, `{max}` and `{objective}`.
    pub started_notice: String,
    /// The `/goal` status while a goal is on the file. Takes `{round}`, `{max}`, `{phase}` and
    /// `{objective}`.
    pub status_notice: String,
    /// The `/goal` status while no goal is on the file.
    pub not_running_notice: String,
    /// Reported when a round starts. Takes `{round}` and `{max}`.
    pub round_notice: String,
    /// Reported when `/goal stop` or an Esc-driven stop ends a goal. Takes `{round}`.
    pub stopped_notice: String,
    /// Reported when a handoff reports the objective done. Takes `{round}` and `{summary}`.
    pub done_notice: String,
    /// Reported when a handoff sets `blocked` and the objective is not done. Takes `{round}` and `{reason}`.
    pub blocked_notice: String,
    /// Reported when a round finishes the round bound unfinished. Takes `{max}` and `{summary}`.
    pub limit_notice: String,
    /// Reported when a round finishes over the token budget. Takes `{tokens}` and `{summary}`.
    /// A file without it reports the limit notice instead.
    pub budget_notice: Option<String>,
    /// Reported when rounds in a row called no tool and the goal ends as idle. Takes `{rounds}` and
    /// `{summary}`.
    pub idle_notice: String,
    /// Reported when a round ended without a valid handoff. Takes `{round}` and `{reason}`.
    pub invalid_handoff_notice: String,
    /// Reported when a round was cut short at its turn bound. Takes `{turns}`.
    pub turn_limit_notice: String,
    /// Reported when a saved goal is restored on resume or a session switch, and is not continued
    /// until `/goal resume`. Takes `{round}`, `{max}` and `{objective}`.
    pub restored_notice: String,
    /// The refusal for `/goal <objective>` while a goal is already on the file. Takes `{phase}`.
    pub already_running: String,
    /// The refusal for `/goal resume` when no saved goal exists.
    pub nothing_to_resume: String,
}
