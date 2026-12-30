use serde::Deserialize;

/// The `[common]` section: strings shared across modules.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommonText {
    pub aborted: String,
    pub bash_unrecorded: String,
    pub bash_cut: String,
    pub resumed: String,
}
