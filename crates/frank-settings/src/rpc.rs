use super::*;

/// The `[rpc]` table of the settings layers: the stdin record and queue caps of `--mode rpc` and
/// `frank daemon rpc`, the daemon wire's record cap, the per-view byte budget of a daemon transcript
/// reply, and the reply line cap of the lane client.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RpcSettings {
    /// Most bytes one stdin record (one JSONL line) may hold.
    #[serde(rename = "stdinMaxBytes")]
    pub max_record_bytes: usize,
    /// How many stdin records may be queued while a turn runs.
    pub stdin_queue_depth: usize,
    /// The daemon-wire record cap, its `\n` included. It is NOT the stdin cap (`max_record_bytes`,
    /// key `rpc.stdinMaxBytes`).
    #[serde(rename = "recordMaxBytes")]
    pub record_max_bytes: usize,
    /// The byte budget for each transcript view in one daemon reply, so a reply stays under the
    /// record cap (`rpc.recordMaxBytes`).
    pub mirror_max_bytes: usize,
    /// Most bytes one daemon reply line may hold when the lane client reads the daemon socket.
    #[serde(rename = "replyMaxBytes")]
    pub reply_max_bytes: usize,
    /// The byte budget of the transcript window an attach or open reply carries.
    pub attach_max_bytes: usize,
    /// Seconds one chat call waits for the daemon's answer. Zero waits with no deadline.
    pub call_timeout_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "rpc.stdinMaxBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "67108864",
        doc: "Most bytes one stdin record (one JSONL line) may hold in `--mode rpc` and `frank daemon rpc`. A longer record is an error naming this key and the mode stops.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "rpc.stdinQueueDepth",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "64",
        doc: "How many stdin records `--mode rpc` and `frank daemon rpc` may hold queued while a turn runs. The reader waits once the queue is full.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "rpc.recordMaxBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "67108864",
        doc: "Most bytes one daemon-wire record may hold, its newline included. It is NOT the stdin cap (`rpc.stdinMaxBytes`). The largest record is a session snapshot whose image blocks are base64: `read.maxImageBytes` defaults to 20 MiB, about 26.7 MiB of base64, and 64 MiB holds a snapshot with more than one image. A longer record is refused, not buffered. Read when the process starts, so after editing it run `frank daemon restart` and restart chats.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "rpc.mirrorMaxBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "8388608",
        doc: "The byte budget per transcript view in one daemon reply. The six transcript views, `control` and `roster` among them, each get this budget, so one reply can carry six times this value (48 MiB at the default 8388608). `rpc.mirrorMaxBytes` times 6 must not exceed `rpc.recordMaxBytes`; load is refused otherwise.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "rpc.replyMaxBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "67108864",
        doc: "Most bytes one daemon reply line may hold when a lane call, the task tool or the board reads the daemon socket. A longer line is an error naming this key and the call fails.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "rpc.attachMaxBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "65536",
        doc: "The byte budget of the transcript window an attach or open reply carries. A client sends it only to a daemon that names attach_window; the daemon never replies with more than `rpc.mirrorMaxBytes`. Older history is loaded with PageUp.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "rpc.callTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds one chat call waits for the daemon's answer before it fails with `daemon call timed out`, so a stalled daemon does not freeze chat keys. Zero waits with no deadline. It does not bound a turn's events (those arrive as broadcasts), a `lane_follow` wait, or an `rpc` line whose reply is the finished work (`bash`, `compact`, `handoff`). Read when the process starts.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let rpc = settings.get::<RpcSettings>();
    Some(match id {
        "rpc.stdinMaxBytes" => rpc.max_record_bytes.to_string(),
        "rpc.stdinQueueDepth" => rpc.stdin_queue_depth.to_string(),
        "rpc.recordMaxBytes" => rpc.record_max_bytes.to_string(),
        "rpc.mirrorMaxBytes" => rpc.mirror_max_bytes.to_string(),
        "rpc.replyMaxBytes" => rpc.reply_max_bytes.to_string(),
        "rpc.attachMaxBytes" => rpc.attach_max_bytes.to_string(),
        "rpc.callTimeoutSecs" => rpc.call_timeout_secs.to_string(),
        _ => return None,
    })
}

impl Group for RpcSettings {
    type Doc = Settings;
    const KEY: &'static str = "rpc";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"stdinMaxBytes = 67108864
stdinQueueDepth = 64
recordMaxBytes = 67108864
mirrorMaxBytes = 8388608
replyMaxBytes = 67108864
attachMaxBytes = 65536
callTimeoutSecs = 30
"#;
}
