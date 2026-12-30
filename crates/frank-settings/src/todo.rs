use super::*;

/// The `[todo]` table of the settings layers: whether a run that stops with open todo items gets a
/// reminder, how many reminders one prompt gets, and when a long run with no todo list gets a
/// reminder to start one.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TodoSettings {
    /// Whether a run that stops with pending or in-progress todo items gets a reminder message.
    pub reminders: bool,
    /// Most stop-time todo reminders and refused hand-ins one prompt gets; a mid-run steer, a harness
    /// reminder or the advisor's follow-up note is not a new prompt.
    pub reminders_max: usize,
    /// Finished tool calls after which a run with no todo list gets a reminder to start one.
    pub start_after_calls: usize,
    /// Session names of the root chats whose todo list is the shared root list. A root registered
    /// with `frank roots` keeps its own list by its session.
    pub standing_chats: Vec<String>,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "todo.reminders",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "true",
        doc: "When a run stops, or an agent hands in with `yield`, while its todo list still has pending or in-progress items, the model is held: a stop gets a reminder as its next message and the run goes on, and a hand-in is refused with the items named. Off, the run stops with the items open and a hand-in is accepted. While on, a compaction also restates the open items after its summary.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "todo.remindersMax",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "3",
        doc: "Most todo reminders one prompt gets: stop reminders and refused hand-ins count together. A mid-run steer, a harness reminder or the advisor's follow-up note is not a new prompt; a queued follow-up starts its own run and gets a new prompt's budget. After that a stop ends the run with the items open, and a hand-in is accepted. 0 sends none.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "todo.standingChats",
        category: Category::Tools,
        ty: SettingTy::List("str"),
        default: r#"["main"]"#,
        doc: "Session names of the root chats whose todo list is the shared root list, `<agent dir>/root-todo.json`: a standing chat takes that list when it starts and folds each change into it, so its list carries across its sessions. A root registered with `frank roots` keeps its own list by its session: on the switch it starts with the items its own `todo` calls named, otherwise empty. Any other root chat starts with an empty list and reopens with its own. Lanes, print runs and `--no-session` runs never use the shared list.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "todo.startAfterCalls",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20",
        doc: "When a run has finished this many tool calls since the newest prompt and the session has no todo list, the model gets one hidden reminder to start one, at most once per prompt. 0 sends none, and so does todo.reminders off.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let todo = settings.get::<TodoSettings>();
    Some(match id {
        "todo.reminders" => todo.reminders.to_string(),
        "todo.remindersMax" => todo.reminders_max.to_string(),
        "todo.standingChats" => todo.standing_chats.join(", "),
        "todo.startAfterCalls" => todo.start_after_calls.to_string(),
        _ => return None,
    })
}

impl Group for TodoSettings {
    type Doc = Settings;
    const KEY: &'static str = "todo";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"reminders = true
remindersMax = 3
startAfterCalls = 20
standingChats = ["main"]
"#;
}
