use super::*;

/// The `[magicKeywords]` table: the switch, and one row per keyword keyed by the word itself.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MagicKeywordsSettings {
    pub enabled: bool,
    pub words: BTreeMap<String, MagicWord>,
}

/// What one magic keyword does to the turn that says it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MagicWord {
    /// The level the turn runs at. The level is raised to it and never lowered, and the session's
    /// own level returns when the turn ends. Clamped to what the model supports.
    pub thinking: Option<ThinkingLevel>,
    /// The text appended to the turn's prompt. The user's own words stay, and the instruction is
    /// read by the model only for that turn.
    pub instruction: Option<String>,
}

/// The keys one `[magicKeywords.words.<word>]` row holds, spelled as the settings file spells them.
pub const WORD_FIELDS: &[&str] = &["thinking", "instruction"];

/// The pattern below stops compiling when a field is added to `MagicWord` or renamed.
const _: fn(&MagicWord) = |row| {
    let MagicWord {
        thinking: _,
        instruction: _,
    } = row;
};

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "magicKeywords.enabled",
        category: Category::Chat,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether a prompt's magic keywords do anything. Off leaves the input box's highlighting alone and applies no keyword to a turn.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "magicKeywords.words.ultrathink.thinking",
        category: Category::Chat,
        ty: SettingTy::Enum(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        default: "xhigh",
        doc: "The thinking level a turn containing `ultrathink` runs at. The level is raised to it and never lowered, clamped to what the model supports, and the session's level returns when the turn ends.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "magicKeywords.words.ultrathink.instruction",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: "Multi-step reasoning: think the problem through before answering, then work it in careful steps and check each one.",
        doc: "Text appended to a prompt whose `ultrathink` stands as prose, telling the model to reason the problem through before answering. Unset appends nothing.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "magicKeywords.words.orchestrate.instruction",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: "Orchestration request for this turn. Scope the whole task first, then delegate every substantial independent piece to task subagents launched together in one message, verify each phase before starting the next, and keep going until every item of the request is done. A trivial self-contained edit is made inline rather than dispatched.",
        doc: "Text appended to a prompt whose `orchestrate` stands as prose: the multi-agent contract of scoping the whole task, delegating independent work in parallel, verifying each phase and continuing until the request is complete. Unset appends nothing.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let words = &settings.get::<MagicKeywordsSettings>().words;
    Some(match id {
        "magicKeywords.enabled" => settings.get::<MagicKeywordsSettings>().enabled.to_string(),
        "magicKeywords.words.ultrathink.thinking" => words
            .get("ultrathink")
            .and_then(|word| word.thinking)
            .map_or_else(|| "unset".to_owned(), |level| level.name().to_owned()),
        "magicKeywords.words.ultrathink.instruction" => instruction(words, "ultrathink")?,
        "magicKeywords.words.orchestrate.instruction" => instruction(words, "orchestrate")?,
        _ => return None,
    })
}

/// The instruction a word appends, or `unset` when it appends none.
fn instruction(words: &BTreeMap<String, MagicWord>, word: &str) -> Option<String> {
    let instruction = words
        .get(word)
        .and_then(|word| word.instruction.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty());
    Some(instruction.unwrap_or("unset").to_owned())
}

impl Group for MagicKeywordsSettings {
    type Doc = Settings;
    const KEY: &'static str = "magicKeywords";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Magic keywords: a standalone lowercase word in a prompt, outside any code, that changes the turn
# it appears in. Each word carries the thinking level its turn runs at (raised to it, never lowered)
# and the instruction appended to the prompt. A word is the table key; add a word by adding a table.
enabled = true

[words.ultrathink]
thinking = "xhigh"
instruction = "Multi-step reasoning: think the problem through before answering, then work it in careful steps and check each one."

[words.orchestrate]
instruction = "Orchestration request for this turn. Scope the whole task first, then delegate every substantial independent piece to task subagents launched together in one message, verify each phase before starting the next, and keep going until every item of the request is done. A trivial self-contained edit is made inline rather than dispatched."
"#;
}
