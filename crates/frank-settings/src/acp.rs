use super::*;

/// The `[acp]` table of the settings layers: the stdin record and queue caps of `--mode acp`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AcpSettings {
    /// Most bytes one stdin record (one JSONL line) may hold.
    #[serde(rename = "stdinMaxBytes")]
    pub max_record_bytes: usize,
    /// How many stdin records may be queued while a turn runs.
    pub stdin_queue_depth: usize,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "acp.stdinMaxBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "67108864",
        doc: "Most bytes one stdin record (one JSONL line) may hold in `--mode acp`. A longer record is an error naming this key and the mode stops.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "acp.stdinQueueDepth",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "64",
        doc: "How many stdin records `--mode acp` may hold queued while a turn runs. The reader waits once the queue is full.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let acp = settings.get::<AcpSettings>();
    Some(match id {
        "acp.stdinMaxBytes" => acp.max_record_bytes.to_string(),
        "acp.stdinQueueDepth" => acp.stdin_queue_depth.to_string(),
        _ => return None,
    })
}

impl Group for AcpSettings {
    type Doc = Settings;
    const KEY: &'static str = "acp";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"stdinMaxBytes = 67108864
stdinQueueDepth = 64
"#;
}
