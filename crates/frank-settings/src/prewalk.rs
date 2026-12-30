use super::*;

/// The `[prewalk]` settings table: what a `--prewalk` run starts on and when it hands over.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrewalkSettings {
    pub model: String,
    pub effort: String,
    pub switch_on: Vec<String>,
    pub max_calls: u64,
}

impl Group for PrewalkSettings {
    type Doc = Settings;
    const KEY: &'static str = "prewalk";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"model = ""
effort = ""
# The first successful call of one of these tools hands over to the seat's model.
switchOn = ["edit", "write"]
# Model replies on the prewalk model before the run hands over regardless.
maxCalls = 40
"#;
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "prewalk.model",
        category: Category::Models,
        ty: SettingTy::Str,
        default: "",
        doc: "The model a `--prewalk` run starts on, as a catalog row (`provider/id`, or an id only one provider has). Empty means `--prewalk` is refused.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "prewalk.effort",
        category: Category::Models,
        ty: SettingTy::Str,
        default: "",
        doc: "The thinking level of the prewalk pass, by its name (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`). Empty keeps the seat's level.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "prewalk.switchOn",
        category: Category::Models,
        ty: SettingTy::List("tool name"),
        default: r#"["edit", "write"]"#,
        doc: "Tool names whose first successful call hands over. That call itself was made by the prewalk model, and the seat model takes the next request.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "prewalk.maxCalls",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "40",
        doc: "The most model replies on the prewalk model in one session, counted across a resume. The reply that reaches it is the last. `0` counts as `1`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let prewalk = settings.get::<PrewalkSettings>();
    Some(match id {
        "prewalk.model" => prewalk.model.clone(),
        "prewalk.effort" => prewalk.effort.clone(),
        "prewalk.switchOn" => prewalk.switch_on.join(","),
        "prewalk.maxCalls" => prewalk.max_calls.to_string(),
        _ => return None,
    })
}
