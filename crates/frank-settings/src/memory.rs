use super::*;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemorySettings {
    pub dir: String,
    pub recall_limit: usize,
    pub resume_entries: usize,
    /// The model the session-end extraction call runs on: a catalog id, `provider/id`, or `@role`
    /// for a `modelRoles` row. A `@role` with no row, or an empty value, means no extraction runs.
    pub model: String,
    pub extract_tokens: u64,
    /// How much stored memory the extraction call lists, in tokens at the app's characters per
    /// token, ranked the way the injected memory is. `0` lists none.
    pub stored_tokens: u64,
    /// Most tokens the extraction reply may use, thinking included. Separate from
    /// `extract_tokens`, which only bounds how much of the session the call reads.
    pub reply_tokens: u64,
    /// Thinking level of the extraction call. It never follows the chat's level.
    pub extract_thinking: ThinkingLevel,
    pub inject_entries: usize,
    pub inject_bytes: usize,
    pub consolidate_after: usize,
    pub consolidate_hours: u64,
    /// Content-token overlap (Jaccard) above which a save merges into an existing note instead of
    /// adding one. `0` turns the near-duplicate check off.
    pub dedupe_overlap: f32,
    /// Whether a seat runs the extraction call. A seat absent from the table extracts.
    pub extract_roles: BTreeMap<String, bool>,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "memory.dir",
        category: Category::Context,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory that holds `memory.jsonl`, the store the `memory` tool reads and writes. Empty means `memory/` in the agent directory. A set value expands `~`, and a relative value resolves against the agent directory. `recall` never creates the directory; the first `remember` does.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "memory.recallLimit",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "10",
        doc: "Most entries one `memory` recall returns when the call names no `limit`, newest first. Must be at least 1; `0` fails the settings load. The default 10 is old Frank's.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.resumeEntries",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "10",
        doc: "Most entries one memory resume returns when the call names no limit, newest first. Must be at least 1; 0 fails the settings load. Default 10, the same as recallLimit.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.model",
        category: Category::Context,
        ty: SettingTy::Str,
        default: "@smol",
        doc: "Model the session-end memory extraction call runs on: a catalog id, `provider/id`, or `@role` for a `modelRoles` row. The default `@smol` reads the `smol` role, and with no such row no extraction runs and the session ends without a model call. An empty value disables extraction too. A selector no catalog row answers is a warning and no extraction. The call carries the extractor contract as its system turn and, on an `openai-completions` row, `response_format: {\"type\":\"json_object\"}`; an `anthropic-messages` row has no such field and relies on the prompt. The reply is read as the first complete JSON object that holds an `ops` array, wherever a fence or a sentence puts it. A reply with no such object ends the session with `warning: memory extraction failed` quoting the reply's first 200 characters, and nothing is written to the store.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.extractTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "3000",
        doc: "How much of the session the extraction call reads, in tokens, at the model's characters per token. A smaller value reads less of a long session, newest turns first. `0` disables the extraction call. The reply's own cap is `memory.replyTokens`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.storedTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "8000",
        doc: "How much of the stored memory the extraction call lists, in tokens at the app's characters per token. Entries are ranked by keyword hits to the session's latest turns, then importance, then newest, and listed while they fit. 0 lists none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.replyTokens",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "16384",
        doc: "Most tokens the extraction reply may use, thinking included. The call is clamped to the model's catalog `maxTokens` when that is smaller. `0` disables the extraction call, the same as `memory.extractTokens` of `0`. A reasoning model spends this budget on thinking before it writes the JSON, so the cap has to leave room for both.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.extractThinking",
        category: Category::Context,
        ty: SettingTy::Enum(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        default: "off",
        doc: "The thinking level the session-end and post-compaction memory extraction call runs at. It never follows the chat's level. `off` asks for no thinking where the model's row can turn it off; a higher level spends `memory.replyTokens` on thinking before the JSON reply.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.injectEntries",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "20",
        doc: "Most memory entries the system prompt's Memory Guidance block carries. Entries are ranked by how many words of the working directory and the latest user message their text holds, then by importance, then by age. `0` injects none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.injectBytes",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "6000",
        doc: "Most bytes of memory entry text the Memory Guidance block carries. An entry that would take the block past this cap is left out and no later entry is tried. `0` injects none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.consolidateAfter",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "200",
        doc: "Entries the store has grown by since the last merge, past which a session end merges duplicate entries: two entries whose texts differ only in case, punctuation or spacing become one, keeping the newer text and the higher importance. Growth is measured against the entry count the last merge left, and a due pass that merged nothing records the count it saw, so deleted entries count against it. `0` merges on any growth, and the hours check still applies.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.consolidateHours",
        category: Category::Context,
        ty: SettingTy::Int,
        default: "24",
        doc: "Hours between memory consolidation runs. A session end that finds no run this recent, by the stamp file in the memory directory, merges duplicates even under memory.consolidateAfter. `0` runs on every session end.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.dedupeOverlap",
        category: Category::Context,
        ty: SettingTy::Float,
        default: "0.5",
        doc: "Content-token overlap a save must reach against an existing note before it updates that note in place instead of adding one: `remember` and the extraction pass return the existing note's id, so rewordings of one fact stay one row. Candidates are entries in the save's own scope and project tag. `1.0` merges only texts with the same content tokens (word order ignored), `0` turns the check off. The default 0.5 comes from the 2026-11-03 memory backup: every merge the replay made there joins two rewordings of one fact, and every pair of notes that are different facts scores far below it.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "memory.extractRoles",
        category: Category::Context,
        ty: SettingTy::Table("bool"),
        default: "{explorer = false, implementer = false, mechanical = false, researcher = false, reviewer = false}",
        doc: "Whether a seat runs the session-end and post-compaction memory extraction call. A seat with no row runs it. The shipped rows turn it off for the worker seats explorer, researcher, implementer, mechanical and reviewer. A chat with no lane seat is the root seat. Set a row to true to turn that seat back on.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "memory.dir" => settings.get::<MemorySettings>().dir.clone(),
        "memory.recallLimit" => settings.get::<MemorySettings>().recall_limit.to_string(),
        "memory.resumeEntries" => settings.get::<MemorySettings>().resume_entries.to_string(),
        "memory.model" => settings.get::<MemorySettings>().model.clone(),
        "memory.extractTokens" => settings.get::<MemorySettings>().extract_tokens.to_string(),
        "memory.storedTokens" => settings.get::<MemorySettings>().stored_tokens.to_string(),
        "memory.replyTokens" => settings.get::<MemorySettings>().reply_tokens.to_string(),
        "memory.extractThinking" => settings
            .get::<MemorySettings>()
            .extract_thinking
            .name()
            .to_owned(),
        "memory.injectEntries" => settings.get::<MemorySettings>().inject_entries.to_string(),
        "memory.injectBytes" => settings.get::<MemorySettings>().inject_bytes.to_string(),
        "memory.consolidateAfter" => settings
            .get::<MemorySettings>()
            .consolidate_after
            .to_string(),
        "memory.consolidateHours" => settings
            .get::<MemorySettings>()
            .consolidate_hours
            .to_string(),
        "memory.dedupeOverlap" => settings.get::<MemorySettings>().dedupe_overlap.to_string(),
        "memory.extractRoles" => {
            serde_json::to_string(&settings.get::<MemorySettings>().extract_roles)
                .unwrap_or_else(|_| "{}".to_owned())
        }
        _ => return None,
    })
}

impl Group for MemorySettings {
    type Doc = Settings;
    const KEY: &'static str = "memory";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"dir = ""
recallLimit = 10
resumeEntries = 10
# The model the session-end extraction call runs on: a catalog id, `provider/id`, or `@role`.
# `@smol` reads the modelRoles `smol` row; with no such row, or an empty value, extraction is off.
model = "@smol"
# How much of the session the extraction call reads, newest turns first. `0` disables the call.
extractTokens = 3000
# How much of the stored memory the extraction call lists, ranked as the injected memory is. `0` lists none.
storedTokens = 8000
# Most tokens the extraction reply may use, thinking included. `0` disables the call.
replyTokens = 16384
# The thinking level of the extraction call. It never follows the chat's level.
extractThinking = "off"
# The entries the Memory Guidance block of the system prompt carries, and the bytes it spends.
injectEntries = 20
injectBytes = 6000
# Merge duplicate entries when the store passes this many entries, or after this many hours.
consolidateAfter = 200
consolidateHours = 24
# Content-token overlap a save must reach against an existing note before it updates that note
# instead of adding one. `0` turns the check off.
dedupeOverlap = 0.5
# Whether a seat runs the extraction call. A seat with no row runs it.
[extractRoles]
explorer = false
implementer = false
mechanical = false
researcher = false
reviewer = false
"#;
}
