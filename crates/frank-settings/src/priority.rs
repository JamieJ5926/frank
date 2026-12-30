use super::*;
use frank_loader::brief::Width;

/// A `width` in a `[priority.<level>]` table: a `task.width` name (`small`, `med`, `max`) or a worker count.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum LevelWidth {
    Name(String),
    Count(usize),
}

/// One `[priority.<level>]` table: how a unit at that priority level is built, landed and launched.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PriorityLevel {
    pub width: LevelWidth,
    pub build: String,
    pub land: String,
    pub launch: String,
    pub pace: String,
    /// A `task.presets` name the level's units run with.
    pub preset: Option<String>,
    pub review_rounds: u32,
    pub panel: String,
}

/// The values the enum-like fields of a level may take.
const BUILD: [&str; 3] = ["normal", "high", "skip"];
const LAND: [&str; 3] = ["normal", "next", "now"];
const LAUNCH: [&str; 2] = ["queued", "above-cap"];
const PACE: [&str; 2] = ["fast", "lean"];
const PANEL: [&str; 2] = ["on", "off"];

/// Each `[priority.<level>]` table must hold values the build, land and launch paths accept.
pub fn check(settings: &Settings) -> Result<()> {
    for (name, level) in &settings.priority {
        match &level.width {
            LevelWidth::Name(width) => ensure!(
                Width::parse(width).is_some(),
                "priority.{name}.width must be one of {} or a number, got \"{width}\"",
                Width::NAMES.join(", ")
            ),
            LevelWidth::Count(count) => ensure!(
                *count >= 1,
                "priority.{name}.width must be at least 1, got {count}"
            ),
        }
        one_of(name, "build", &level.build, &BUILD)?;
        one_of(name, "land", &level.land, &LAND)?;
        one_of(name, "launch", &level.launch, &LAUNCH)?;
        one_of(name, "pace", &level.pace, &PACE)?;
        one_of(name, "panel", &level.panel, &PANEL)?;
    }
    Ok(())
}

/// The `reviewRounds` of the level the brief's first `priority:` line names, its first word lower-cased. No such
/// line, or a level no `[priority.<level>]` table defines, reads `normal`; a level the table lacks is 0 rounds.
pub fn review_rounds(settings: &Settings, brief: &str) -> u32 {
    let named = brief
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("priority:"))
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_lowercase);
    let level = named
        .filter(|name| settings.priority.contains_key(name))
        .unwrap_or_else(|| "normal".to_owned());
    settings
        .priority
        .get(&level)
        .map_or(0, |level| level.review_rounds)
}

/// Refuses a `--priority` or brief level that no `[priority.<level>]` table defines, naming the valid levels.
pub fn check_level(settings: &Settings, level: &str) -> std::result::Result<(), String> {
    if settings.priority.contains_key(level) {
        return Ok(());
    }
    let valid: Vec<&str> = settings.priority.keys().map(String::as_str).collect();
    Err(format!(
        "unknown priority level \"{level}\"; valid levels: {}",
        valid.join(", ")
    ))
}

/// Whether the named `[priority.<level>]` table sets `pace` to `lean`. No level, or a name no table defines, is not lean.
pub fn lean(settings: &Settings, level: Option<&str>) -> bool {
    level
        .and_then(|name| settings.priority.get(name))
        .is_some_and(|found| found.pace == "lean")
}

fn one_of(name: &str, field: &str, value: &str, allowed: &[&str]) -> Result<()> {
    ensure!(
        allowed.contains(&value),
        "priority.{name}.{field} must be one of {}, got \"{value}\"",
        allowed.join(", ")
    );
    Ok(())
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "priority",
    category: Category::Lanes,
    ty: SettingTy::Table("level"),
    default: "urgent, high, normal, low, background",
    doc: "The five priority levels a brief's `priority:` line picks, one `[priority.<level>]` table each; `config show` prints each as `priority.<level>.<field>`. Fields: `width` (a `task.width` name or a worker count), `build` (normal|high|skip; skip runs the unit's cargo on the next free slot ahead of every queue), `land` (normal|next|now; now lands ahead of every other ready head), `launch` (queued|above-cap), `pace` (fast|lean), `preset` (a `task.presets` name, optional), `reviewRounds` and `panel` (on|off). A bad value fails settings load and names the key.",
    project_settable: false,
    apply: Apply::NextTurn,
    scope: Scope::Machine,
}];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "priority" => {
            if settings.priority.is_empty() {
                "{}".to_owned()
            } else {
                settings
                    .priority
                    .iter()
                    .map(|(name, level)| format!("{name}={}", level_fields(level)))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        _ => return None,
    })
}

/// The fields of one level, space-separated, as `config show` prints them.
fn level_fields(level: &PriorityLevel) -> String {
    let width = match &level.width {
        LevelWidth::Name(name) => name.clone(),
        LevelWidth::Count(count) => count.to_string(),
    };
    let mut fields = vec![
        format!("width:{width}"),
        format!("build:{}", level.build),
        format!("land:{}", level.land),
        format!("launch:{}", level.launch),
        format!("pace:{}", level.pace),
    ];
    if let Some(preset) = &level.preset {
        fields.push(format!("preset:{preset}"));
    }
    fields.push(format!("panel:{}", level.panel));
    fields.push(format!("reviewRounds:{}", level.review_rounds));
    fields.join(" ")
}
