use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReplaySettings {
    pub default_reps: u32,
    pub max_reps: u32,
}

impl ReplaySettings {
    pub fn reps(&self, asked: Option<u32>) -> Result<u32, TooManyReps> {
        let reps = asked.unwrap_or(self.default_reps);
        if reps == 0 || reps > self.max_reps {
            return Err(TooManyReps {
                asked: reps,
                max: self.max_reps,
                from_flag: asked.is_some(),
            });
        }
        Ok(reps)
    }
}

/// A refused rep count. `from_flag` says whether it came from `--n` or from `replay.defaultReps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooManyReps {
    pub asked: u32,
    pub max: u32,
    pub from_flag: bool,
}

impl std::fmt::Display for TooManyReps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.asked, self.from_flag) {
            (0, true) => write!(f, "`--n 0` is below 1"),
            (0, false) => write!(f, "`replay.defaultReps` is below 1"),
            (asked, true) => write!(
                f,
                "{asked} reps is over replay.maxReps, which is {}",
                self.max
            ),
            (asked, false) => write!(
                f,
                "replay.defaultReps ({asked}) is over replay.maxReps, which is {}",
                self.max
            ),
        }
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "replay.defaultReps",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "1",
        doc: "Reps one frank replay runs when --n is not given. At least 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "replay.maxReps",
        category: Category::Sessions,
        ty: SettingTy::Int,
        default: "20",
        doc: "The most reps one frank replay runs. A larger --n, or replay.defaultReps, is refused before any session is forked. At least 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "replay.defaultReps" => settings.get::<ReplaySettings>().default_reps.to_string(),
        "replay.maxReps" => settings.get::<ReplaySettings>().max_reps.to_string(),
        _ => return None,
    })
}

impl Group for ReplaySettings {
    type Doc = Settings;
    const KEY: &'static str = "replay";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"defaultReps = 1
maxReps = 20
"#;
}
