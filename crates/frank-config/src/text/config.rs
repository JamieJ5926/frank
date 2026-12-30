use serde::Deserialize;

/// The `[config]` section: the strings the config loader prints.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfigText {
    pub bash_shell_flag: String,
}
