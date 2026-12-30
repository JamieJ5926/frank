use super::*;
use crate::task::TaskSettings;

/// One `[experiments.<name>]` table: the seats whose lanes are split across the arms.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Experiment {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub seats: Vec<String>,
    #[serde(default)]
    pub arms: BTreeMap<String, Arm>,
}

/// One `[experiments.<name>.arms.<arm>]` table. With neither key it is the control arm.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Arm {
    /// A `task.presets` name that sets only `model`, `effort` and `budget`.
    pub preset: Option<String>,
    /// The lane's plan tag, also added to its brief as a `Planner:` line.
    pub plan: Option<String>,
}

/// The enabled experiment naming `seat`, with its name.
pub fn for_seat<'a>(settings: &'a Settings, seat: &str) -> Option<(&'a str, &'a Experiment)> {
    enabled(settings).find(|(_, experiment)| experiment.seats.iter().any(|named| named == seat))
}

fn enabled(settings: &Settings) -> impl Iterator<Item = (&str, &Experiment)> {
    settings
        .experiments
        .iter()
        .filter(|(_, experiment)| experiment.enabled)
        .map(|(name, experiment)| (name.as_str(), experiment))
}

/// The rules an enabled experiment holds within one layer. An off experiment is not checked.
pub fn check(settings: &Settings) -> Result<()> {
    let mut seats = BTreeMap::new();
    for (name, experiment) in enabled(settings) {
        ensure!(
            valid_name(name),
            "experiments.{name:?}: the name must not be empty or hold a control character"
        );
        ensure!(
            !experiment.seats.is_empty(),
            "experiments.{name}.seats must not be empty"
        );
        ensure!(
            experiment.arms.len() >= 2,
            "experiments.{name}.arms must hold at least two arms, got {}",
            experiment.arms.len()
        );
        for (arm_name, arm) in &experiment.arms {
            ensure!(
                valid_name(arm_name),
                "experiments.{name}.arms.{arm_name:?}: the name must not be empty or hold a control character"
            );
            if let Some(plan) = &arm.plan {
                ensure!(
                    !plan.trim().is_empty() && !plan.chars().any(char::is_control),
                    "experiments.{name}.arms.{arm_name}.plan must not be blank or hold a control character, got {plan:?}"
                );
            }
        }
        for seat in &experiment.seats {
            if let Some(other) = seats.insert(seat.as_str(), name)
                && other != name
            {
                bail!(
                    "experiments.{name}.seats: seat \"{seat}\" is already in the enabled experiments.{other}"
                );
            }
        }
    }
    Ok(())
}

/// Each arm's preset must exist and set only `model`, `effort` and `budget`: the task tool fills the
/// other fields before the daemon sees the lane. Presets may come from another layer, so this runs on
/// the merged settings only.
pub fn check_presets(settings: &Settings) -> Result<()> {
    let presets = &settings.get::<TaskSettings>().presets;
    for (name, experiment) in enabled(settings) {
        for (arm_name, arm) in &experiment.arms {
            let Some(preset_name) = &arm.preset else {
                continue;
            };
            let key = format!("experiments.{name}.arms.{arm_name}.preset");
            let Some(preset) = presets.get(preset_name) else {
                bail!("{key}: no task.presets.{preset_name} is configured");
            };
            let refused = [
                ("width", preset.width.is_some()),
                ("solutionSpace", preset.solution_space.is_some()),
                ("agent", preset.agent.is_some()),
                ("panel", preset.panel.is_some()),
                ("playbooks", preset.playbooks.is_some()),
            ];
            if let Some((field, _)) = refused.iter().find(|(_, set)| *set) {
                bail!(
                    "{key}: task.presets.{preset_name}.{field} is set, and an arm preset may set only model, effort and budget"
                );
            }
        }
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(char::is_control)
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "experiments",
    category: Category::Lanes,
    ty: SettingTy::Table("experiment"),
    default: "{}",
    doc: "Experiments that split a seat's lanes across named arms, one `[experiments.<name>]` table each with `enabled` (default false), `seats` and at least two `arms.<arm>` tables, each with an optional `preset` (a `task.presets` name that sets only `model`, `effort` and `budget`) and an optional `plan` (the lane's plan tag). A bad value in an enabled experiment fails settings load and names the key. Global layer only; the next lane started uses a change.",
    project_settable: false,
    apply: Apply::NewAgent,
    scope: Scope::Agent,
}];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "experiments" => {
            if settings.experiments.is_empty() {
                "{}".to_owned()
            } else {
                settings
                    .experiments
                    .iter()
                    .map(|(name, experiment)| format!("{name}={}", experiment_fields(experiment)))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        _ => return None,
    })
}

/// The fields of one experiment, space-separated, as `config show` prints them.
fn experiment_fields(experiment: &Experiment) -> String {
    let mut fields = vec![
        format!("enabled:{}", experiment.enabled),
        format!("seats:{}", experiment.seats.join("+")),
    ];
    for (name, arm) in &experiment.arms {
        let mut set = Vec::new();
        if let Some(preset) = &arm.preset {
            set.push(format!("preset:{preset}"));
        }
        if let Some(plan) = &arm.plan {
            set.push(format!("plan:{plan}"));
        }
        fields.push(format!("arm:{name}({})", set.join(" ")));
    }
    fields.join(" ")
}
