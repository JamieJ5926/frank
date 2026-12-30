use super::*;

/// The `[factory]` table: whether Frank offers the parts for running many agents.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FactorySettings {
    pub enabled: bool,
    pub check_command: String,
    pub check_timeout_secs: u64,
    pub finish: String,
    pub branch: String,
}

impl FactorySettings {
    /// Whether `frank land` lands this project's work: the factory is on and the project names a check.
    pub fn lands_here(&self) -> bool {
        self.enabled && !self.check_command.trim().is_empty()
    }
}

/// The tools the factory's agents use. While `factory.enabled` is on and no layer sets `defaultTools`,
/// these are added to the effective `defaultTools` by [`apply_factory_defaults`]. A new agent type adds
/// its tool names here.
pub const FACTORY_TOOLS: [&str; 6] = ["hub", "board_list", "board_add", "board_claim", "board_update", "report_write"];

/// Applies what the factory adds while `factory.enabled` is on. Each factory tool name that
/// `settings.default_tools` lacks is added at its end, unless a layer set `defaultTools`. The
/// effective `prompt.delegation` becomes `delegate`, unless a layer set it, so a seat with no
/// `delegation` of its own can start a reviewer. `sources` has no entry for a key no layer set, so
/// the shipped default applies. The layers call it on the settings they just built from the merged
/// table, so a value computed here is never applied twice, and a switch a later layer turns off
/// adds nothing. Nothing here is written to a file: a save writes only the key it names, and the
/// rebuilt table holds only the layer files and profile patches, never this result.
pub fn apply_factory_defaults(settings: &mut Settings, sources: &BTreeMap<String, Origin>) {
    if !settings.get::<FactorySettings>().enabled {
        return;
    }
    if !sources.contains_key("defaultTools") {
        for tool in FACTORY_TOOLS {
            if !settings.default_tools.iter().any(|name| name == tool) {
                settings.default_tools.push(tool.to_owned());
            }
        }
    }
    if !sources.contains_key("prompt.delegation") {
        settings.get_mut::<prompt::PromptSettings>().delegation = frank_types::Delegation::Delegate;
    }
}

pub const ROWS: &[SettingMeta] = &[SettingMeta {
        id: "factory.enabled",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Offer the parts for running many agents: the extra agent types, runbooks, board, inbox and landing. Off by default. An update never turns it on. Set it with frank factory on. With it on, agents may also start agents that write and check, unless you set `prompt.delegation` yourself. Global layer only.",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "factory.checkCommand",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "One shell line that checks the project. `frank land` runs it with sh -c in a scratch copy of the finished branch with its target merged in, before it moves any ref. A non-zero exit refuses the landing. Empty, the default, means this project does not land here.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "factory.checkTimeoutSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "900",
        doc: "Seconds `factory.checkCommand` may run. A check still running at the limit is killed with its process group, and the landing is refused. The daemon stops a whole landing after lanes.landTimeoutSecs, so keep this lower.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "factory.finish",
        category: Category::Lanes,
        ty: SettingTy::Enum(&["branch", "pullRequest"]),
        default: "branch",
        doc: "How a checked branch finishes. `branch` merges it into the local branch `factory.branch` and moves only that ref. `pullRequest` pushes the lane's branch to the remote, never forced, and opens a pull request into `factory.branch`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "factory.branch",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "For `factory.finish` `branch`, the local branch a finished lane's work is merged into; empty refuses the landing, and a branch that does not exist yet starts at the project's default branch. For `pullRequest`, the branch the pull request asks to merge into; empty means the remote's default branch.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "factory.enabled" => settings.get::<FactorySettings>().enabled.to_string(),
        "factory.checkCommand" => settings.get::<FactorySettings>().check_command.clone(),
        "factory.checkTimeoutSecs" => settings.get::<FactorySettings>().check_timeout_secs.to_string(),
        "factory.finish" => settings.get::<FactorySettings>().finish.clone(),
        "factory.branch" => settings.get::<FactorySettings>().branch.clone(),
        _ => return None,
    })
}

impl Group for FactorySettings {
    type Doc = Settings;
    const KEY: &'static str = "factory";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Offer the parts for running many agents: the extra agent types, runbooks, board, inbox and landing. Off by default; `frank host update` never sends `enabled` to a peer.
enabled = false
# The shell line that checks the project before a landing. Empty means this project does not land here.
checkCommand = ""
# Seconds the check may run before it is killed.
checkTimeoutSecs = 900
# How a checked branch finishes: "branch" merges it locally, "pullRequest" opens a pull request.
finish = "branch"
# The branch a landing merges into (for pullRequest, the branch the pull request targets). Empty for branch refuses.
branch = ""
"#;
}
