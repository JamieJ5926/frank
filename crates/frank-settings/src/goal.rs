use super::*;

/// The goal-mode settings, from the `[goal]` settings table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GoalSettings {
    /// Rounds one goal runs at most before it stops itself.
    pub max_rounds: u32,
    /// Rounds in a row without one tool call before the goal ends `idle`; `0` is off.
    pub max_idle_rounds: u32,
    /// Turns one round runs at most before the round is cut short.
    pub max_turns_per_round: u32,
    /// Tokens one goal may spend across its rounds before it stops; `0` is no cap.
    pub max_tokens: u64,
    /// The round prompt file. A relative path resolves against the agent directory, and `~`
    /// expands; the embedded copy stands in at the default path.
    pub prompt: String,
    /// Shell command the host runs when a round reports `done`. Exit 0 accepts the `done`; any
    /// other result keeps the goal going. Empty runs no check.
    pub done_check: String,
    /// Seconds the done check may run before it counts as a failed check.
    pub done_check_timeout_secs: u64,
    /// Seconds a round's start waits on running background jobs; `0` is no limit.
    pub background_wait_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "goal.maxRounds",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "8",
        doc: "Rounds one goal runs at most, counted from `/goal <objective>` or `--goal <objective>`. A round that reports `done` ends the goal sooner; a round that finishes the bound with the objective unfinished ends the goal with `limit reached`. `0` counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "goal.maxIdleRounds",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "3",
        doc: "Rounds in a row a goal (`/goal <objective>` or `--goal <objective>`) may run without one tool call before it ends with `idle`. Any tool call starts the count again, and a round with a background job or child agent of this chat running is not idle. `/goal resume` continues an idle goal with a new count. `0` turns it off.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "goal.maxTurnsPerRound",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "24",
        doc: "Turns one goal round runs at most. A turn is one model call with the tool calls it asks for; a round that reaches the bound is cut short where it stands, and a round cut short before its handoff ends the goal. `0` counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "goal.maxTokens",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "0",
        doc: "Tokens one goal may spend across its rounds, counted from `/goal <objective>` or `--goal <objective>`. The count is every model call the goal's rounds make, and a goal that reaches the cap ends with `limit reached` after the round that crossed it. `0` is no cap, which is the default.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "goal.prompt",
        category: Category::Chat,
        ty: SettingTy::Path,
        default: "assets/prompts/goal_round.md",
        doc: "The prompt file a goal round sends: the objective, the round number, the round and turn bounds, the last round's handoff, and the handoff schema. `{objective}`, `{round}`, `{max_rounds}`, `{max_turns}` and `{previous}` are filled by the round. A relative path resolves against the agent directory, and `~` expands. The embedded copy is used when no file exists at the default path; a missing file elsewhere stops `/goal` and `--goal` with an error naming this key.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "goal.doneCheck",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: "",
        doc: "Shell command a round that reports `done` must pass before the goal ends. It runs in the directory the host runs from. Exit 0 accepts the `done`; any other result, or a run past `goal.doneCheckTimeoutSecs`, keeps the goal going, and the round after it is told the command's output. Empty runs no check, and a `done` with an evidence line ends the goal.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "goal.doneCheckTimeoutSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds `goal.doneCheck` may run before it is stopped and counted as a failed check. Only read while `goal.doneCheck` is set.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "goal.backgroundWaitSecs",
        category: Category::Chat,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds the start of a `--goal` round waits on this chat's running background jobs. A job still running past the bound keeps running and the round starts, so a hung job cannot stall the goal. Child agents are waited for without this bound. `0` waits with no limit.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "goal.maxRounds" => settings.get::<GoalSettings>().max_rounds.to_string(),
        "goal.maxIdleRounds" => settings.get::<GoalSettings>().max_idle_rounds.to_string(),
        "goal.maxTurnsPerRound" => settings
            .get::<GoalSettings>()
            .max_turns_per_round
            .to_string(),
        "goal.maxTokens" => settings.get::<GoalSettings>().max_tokens.to_string(),
        "goal.prompt" => settings.get::<GoalSettings>().prompt.clone(),
        "goal.doneCheck" => settings.get::<GoalSettings>().done_check.clone(),
        "goal.doneCheckTimeoutSecs" => settings
            .get::<GoalSettings>()
            .done_check_timeout_secs
            .to_string(),
        "goal.backgroundWaitSecs" => settings
            .get::<GoalSettings>()
            .background_wait_secs
            .to_string(),
        _ => return None,
    })
}

impl Group for GoalSettings {
    type Doc = Settings;
    const KEY: &'static str = "goal";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Goal mode bounds. A goal runs at most `maxRounds` rounds; each round runs at most `maxTurnsPerRound`
# model calls, and a round that reaches that bound is cut where it stands. A round that ends with a
# handoff reporting `done` ends the goal sooner. `maxTokens` caps the tokens a goal spends across its
# rounds; `0` is no cap. `goal.prompt` names the round prompt file, resolved
# like `plan.instruction`. `doneCheck` is a shell command a `done` round must pass; empty runs none.
# `backgroundWaitSecs` bounds how long a round's start waits on background jobs; `0` is no limit.
# A goal ends `idle` after `maxIdleRounds` rounds in a row without a tool call; `0` is off.
maxRounds = 8
maxIdleRounds = 3
maxTurnsPerRound = 24
maxTokens = 0
prompt = "assets/prompts/goal_round.md"
doneCheck = ""
doneCheckTimeoutSecs = 300
backgroundWaitSecs = 300
"#;
}
