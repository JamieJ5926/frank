use super::*;

/// The `[actions]` settings table: read-only commands the advisor may run and attach to a note.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ActionsSettings {
    pub enabled: bool,
    /// Off by default: an action's output is attached to the advisor note only when this is on.
    pub advisor: bool,
    pub timeout_ms: u64,
    pub output_max_bytes: usize,
    pub max_per_note: usize,
    pub list: BTreeMap<String, ActionSpec>,
}

/// The shipped defaults live in `ROWS`; this reads them the way `session::row_default` reads its own.
impl Default for ActionsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            advisor: false,
            timeout_ms: row_default("actions.timeoutMs"),
            output_max_bytes: row_default("actions.outputMaxBytes"),
            max_per_note: row_default("actions.maxPerNote"),
            list: BTreeMap::new(),
        }
    }
}

fn row_default<T: std::str::FromStr>(id: &str) -> T {
    let row = ROWS
        .iter()
        .find(|row| row.id == id)
        .unwrap_or_else(|| panic!("{id} has a row"));
    row.default
        .parse()
        .unwrap_or_else(|_| panic!("the {id} row default parses"))
}

/// A zero action timeout gives an action no time to run, so the load refuses it and names the key,
/// as the sibling timeout keys do.
pub(crate) fn check(settings: &Settings) -> Result<()> {
    ensure!(
        settings.actions.timeout_ms >= 1,
        "actions.timeoutMs must be at least 1, got 0"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct ActionSpec {
    pub argv: Vec<String>,
    pub advisor_match: String,
}

/// The keys one `[actions.list.<name>]` row holds, spelled as the settings file spells them.
pub const ACTION_FIELDS: &[&str] = &["argv", "advisorMatch"];

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "actions.enabled",
        category: Category::Models,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Run actions listed in `[actions.list]` and attach their output to the advisor note. Default true.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "actions.advisor",
        category: Category::Models,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Attach a matched action's output to a DO NOW line of the advisor note. Default false.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "actions.timeoutMs",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "5000",
        doc: "Milliseconds an action may run before it is stopped and recorded with exit `timeout`. Default 5000.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "actions.outputMaxBytes",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "4000",
        doc: "Maximum bytes of an action's output kept, from the head. Default 4000.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "actions.maxPerNote",
        category: Category::Models,
        ty: SettingTy::Int,
        default: "3",
        doc: "Maximum distinct actions whose output is attached to one note. Default 3.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "actions.enabled" => settings.actions.enabled.to_string(),
        "actions.advisor" => settings.actions.advisor.to_string(),
        "actions.timeoutMs" => settings.actions.timeout_ms.to_string(),
        "actions.outputMaxBytes" => settings.actions.output_max_bytes.to_string(),
        "actions.maxPerNote" => settings.actions.max_per_note.to_string(),
        _ => return None,
    })
}
