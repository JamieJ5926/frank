use super::*;

/// The cost dial's execution model default. `plan.costModel`'s `SettingMeta` default and the `[plan]` defaults both expand it, so the literal appears once.
macro_rules! plan_cost_model_default {
    () => {
        "anthropic/claude-haiku-5-5"
    };
}

/// The plan-mode settings, from the `[plan]` settings table.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlanSettings {
    pub instruction: String,
    pub dial: String,
    pub cost_model: String,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "plan.instruction",
        category: Category::Chat,
        ty: SettingTy::Path,
        default: "assets/prompts/plan_mode.md",
        doc: "The instruction file plan mode appends to the system prompt. A relative path resolves against the agent directory, and `~` expands. The embedded copy is used when no file exists at the default path. A missing file fails the agent rebuild plan mode needs: `/plan` reports it and stays off, and `--plan`, `/reload`, `/new` and `/resume` fail while plan mode is on.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "plan.dial",
        category: Category::Chat,
        ty: SettingTy::Enum(&["speed", "cost"]),
        default: "speed",
        doc: "The speed or cost dial `frank -p --plan-yolo` runs its execution turn on. `speed` runs it on the planning model. `cost` runs it on `plan.costModel` unless `--plan-yolo-into` names a model. `--dial` overrides it for one run.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "plan.costModel",
        category: Category::Chat,
        ty: SettingTy::Str,
        default: plan_cost_model_default!(),
        doc: "The execution model of the cost dial: the model `frank -p --plan-yolo` runs its execution turn on when `plan.dial` is `cost` and `--plan-yolo-into` names none.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "plan.instruction" => settings.get::<PlanSettings>().instruction.clone(),
        "plan.dial" => settings.get::<PlanSettings>().dial.clone(),
        "plan.costModel" => settings.get::<PlanSettings>().cost_model.clone(),
        _ => return None,
    })
}

impl Group for PlanSettings {
    type Doc = Settings;
    const KEY: &'static str = "plan";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = concat!(
        r#"# `plan.instruction` names the instruction file plan mode appends to the system prompt. A relative
# path resolves against the agent directory, and `~` expands. The embedded copy stands in when no
# file exists at the default path; a missing file fails the rebuild plan mode needs, naming the key.
instruction = "assets/prompts/plan_mode.md"
# `plan.dial` is the speed or cost dial `frank -p --plan-yolo` runs its execution turn on: `speed` keeps the
# planning model, `cost` runs `plan.costModel`. `--dial` overrides it for one run.
dial = "speed"
# `plan.costModel` is the execution model of the cost dial, used when `--plan-yolo-into` names none.
costModel = ""#,
        plan_cost_model_default!(),
        r#""
"#
    );
}
