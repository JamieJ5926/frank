use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IsolationSettings {
    pub backend: String,
    pub lane_root: Option<String>,
    pub bounded_excludes: Vec<String>,
    pub connect_timeout_secs: u64,
    pub exec_cap_secs: u64,
    pub probe_grace_secs: u64,
    pub control_grace_secs: u64,
    pub ssh: IsolationSshSettings,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IsolationSshSettings {
    pub user: String,
    pub host: String,
    pub key: Option<String>,
    pub base: String,
    pub port: u16,
    pub control_path: String,
}

