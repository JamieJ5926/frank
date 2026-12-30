use serde::Deserialize;

/// The `[tools.ask]` section: the strings the `ask` tool prints and its picker labels.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AskText {
    pub invalid_args: String,
    pub answer_count: String,
    pub answers_header: String,
    pub open: String,
    pub reserved_label: String,
    pub too_many_questions: String,
    pub duplicate_id: String,
    pub duplicate_label: String,
    pub selected: String,
    pub no_selection: String,
    pub cancelled: String,
    pub custom_input: String,
    pub custom_input_inline: String,
    /// The mark drawn before typed text in the multi-question answer rows.
    pub typed_mark: String,
    pub empty_answer: String,
    pub cancelled_answer: String,
    pub other_label: String,
    pub reserved_labels: Vec<String>,
}
