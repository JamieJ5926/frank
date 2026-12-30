use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct UsageDump {
    #[serde(alias = "generated_at_ms")]
    pub generated_ms: Option<u64>,
    pub db: Option<String>,
    #[serde(default, alias = "rows", deserialize_with = "deserialize_rows")]
    pub requests: Vec<UsageRow>,
    #[serde(default, deserialize_with = "deserialize_rows")]
    pub hours: Vec<UsageRow>,
    #[serde(default)]
    pub meta: Value,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct UsageRow {
    #[serde(flatten)]
    pub fields: BTreeMap<String, Value>,
    #[serde(default)]
    pub missing: Vec<String>,
}

fn deserialize_rows<'de, D>(deserializer: D) -> Result<Vec<UsageRow>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Rows {
        Array(Vec<UsageRow>),
        Object(BTreeMap<String, UsageRow>),
    }
    Ok(match Rows::deserialize(deserializer)? {
        Rows::Array(rows) => rows,
        Rows::Object(rows) => rows.into_values().collect(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    Dump,
    StagedFile,
}

#[derive(Debug, Clone)]
pub struct UsageSnapshot {
    pub dump: UsageDump,
    pub source: UsageSource,
    pub source_mtime: Option<String>,
    pub request_count: usize,
    pub binary_path: PathBuf,
    pub error: Option<String>,
    pub loaded: bool,
}

impl Default for UsageSnapshot {
    fn default() -> Self {
        Self {
            dump: UsageDump::default(),
            source: UsageSource::Dump,
            source_mtime: None,
            request_count: 0,
            binary_path: binary_path(),
            error: None,
            loaded: false,
        }
    }
}

fn binary_path() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".local/bin/frank-usage-dump")
}
