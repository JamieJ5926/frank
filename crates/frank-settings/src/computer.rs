use super::*;

/// The `[computer]` table: the driver the nine `computer_*` tools run.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComputerSettings {
    /// Program the nine `computer_*` tools run: windows, screenshots, accessibility trees, input
    /// and sequences.
    pub driver_path: String,
    /// Seconds one driver call may take to answer.
    pub call_timeout_secs: u64,
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
    id: "computer.driverPath",
    category: Category::Tools,
    ty: SettingTy::Path,
    default: "cua-driver",
    doc: "Program the nine `computer_*` tools run to read and drive the desktop. A bare name is found on `PATH`. The tools are offered whenever the key is set, and a call fails when the program is missing. Global layer only.",
    project_settable: false,
    apply: Apply::NewAgent,
    scope: Scope::Machine,
}, SettingMeta {
    id: "computer.callTimeoutSecs",
    category: Category::Tools,
    ty: SettingTy::Int,
    default: "30",
    doc: "Seconds one driver call from a `computer_*` tool may take to answer. Past it the call fails and the driver process is killed. Global layer only.",
    project_settable: false,
    apply: Apply::NewAgent,
    scope: Scope::Machine,
}];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "computer.driverPath" => settings.get::<ComputerSettings>().driver_path.clone(),
        "computer.callTimeoutSecs" => settings.get::<ComputerSettings>().call_timeout_secs.to_string(),
        _ => return None,
    })
}

impl Group for ComputerSettings {
    type Doc = Settings;
    const KEY: &'static str = "computer";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The nine native desktop tools. The driver is a program name looked up on PATH.
driverPath = "cua-driver"
callTimeoutSecs = 30
"#;
}
