use super::*;
use anyhow::{Result, ensure};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MsgSettings {
    pub enabled: bool,
    pub dir: String,
    pub root_name: String,
    pub default_room: String,
    pub history_limit: usize,
    pub wait_timeout_ms: u64,
    pub pointer_excerpt_chars: usize,
    pub pointer_max_bytes: usize,
    pub wake_on_routine: bool,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "msg.enabled",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Offer the `hub` tool and the chat's agent view. Off, agents cannot message each other and the chat shows no agent mail.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "msg.dir",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "msg",
        doc: "Directory under the agent directory holding one inbox file and one cursor file per agent, inside a folder named for the working directory.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "msg.rootName",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "root",
        doc: "The root agent's id on the hub. Agents reach the root by this name or by the literal `root`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "msg.defaultRoom",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "main",
        doc: "Room a channel operation uses when it names none.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "msg.historyLimit",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "200",
        doc: "Most envelopes one inbox read returns. At least 1; 0 fails the load.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "msg.waitTimeoutMs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "30000",
        doc: "Default deadline of `hub wait`, in milliseconds. `timeoutMs` on the call wins. At least 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "msg.pointerExcerptChars",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "160",
        doc: "Characters of each message body shown in the root chat's mail pointer row. 0 shows no body.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "msg.pointerMaxBytes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2048",
        doc: "Byte budget of one `<mail-pointers>` block sent to the root chat. The first pointer always fits; the rest are counted in one more row once the budget is spent.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "msg.wakeOnRoutine",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "false",
        doc: "When off, a scheduled lane's routine report posts no mail/pointer and does not wake the root; unknown/other opener counts as routine, while READY/BLOCKED/PARTIAL/SEV and non-scheduled lanes always wake. The report is still readable with `frank lane show --report`. On restores the wake for routine reports too.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "msg.enabled" => settings.get::<MsgSettings>().enabled.to_string(),
        "msg.dir" => settings.get::<MsgSettings>().dir.clone(),
        "msg.rootName" => settings.get::<MsgSettings>().root_name.clone(),
        "msg.defaultRoom" => settings.get::<MsgSettings>().default_room.clone(),
        "msg.historyLimit" => settings.get::<MsgSettings>().history_limit.to_string(),
        "msg.waitTimeoutMs" => settings.get::<MsgSettings>().wait_timeout_ms.to_string(),
        "msg.pointerExcerptChars" => settings
            .get::<MsgSettings>()
            .pointer_excerpt_chars
            .to_string(),
        "msg.pointerMaxBytes" => settings.get::<MsgSettings>().pointer_max_bytes.to_string(),
        "msg.wakeOnRoutine" => settings.get::<MsgSettings>().wake_on_routine.to_string(),
        _ => return None,
    })
}

impl Group for MsgSettings {
    type Doc = Settings;
    const KEY: &'static str = "msg";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Inter-agent messaging. `dir` is under the agent directory, inside a folder named for the
# working directory, and holds one inbox file per agent.
enabled = true
dir = "msg"
rootName = "root"
defaultRoom = "main"
historyLimit = 200
waitTimeoutMs = 30000
pointerExcerptChars = 160
pointerMaxBytes = 2048
wakeOnRoutine = false
"#;
}

pub fn check(settings: &Settings) -> Result<()> {
    // A zero cap makes every inbox read and `hub wait` return nothing, so mail arrives and is never
    // readable; a zero default wait makes `hub wait` return at once.
    ensure!(
        settings.get::<MsgSettings>().history_limit >= 1,
        "msg.historyLimit must be at least 1, got {}",
        settings.get::<MsgSettings>().history_limit
    );
    ensure!(
        settings.get::<MsgSettings>().wait_timeout_ms >= 1,
        "msg.waitTimeoutMs must be at least 1, got {}",
        settings.get::<MsgSettings>().wait_timeout_ms
    );
    Ok(())
}
