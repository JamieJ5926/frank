use serde::Deserialize;

/// The `[tui.plan]` section: the plan-mode labels the footer and the `/plan-review` overlay draw,
/// and the notices `/plan` and `/plan-review` report.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanText {
    /// The footer's plan segment, drawn while plan mode is on.
    pub label: String,
    /// The title on the `/plan-review` frame's top rule.
    pub review_title: String,
    /// The visible rows on the frame's top rule: `{from}`, `{to}` and `{total}`.
    pub review_position: String,
    /// The key row pinned on the frame's bottom rule: its keys.
    pub review_footer: String,
    /// Drawn in the overlay when there is no plan text yet.
    pub review_empty: String,
    /// The `/plan` notice when it turns plan mode on.
    pub on_notice: String,
    /// The `/plan` notice when it turns plan mode off.
    pub off_notice: String,
    /// The `/plan-review` notice when plan mode is off.
    pub review_not_active: String,
}
