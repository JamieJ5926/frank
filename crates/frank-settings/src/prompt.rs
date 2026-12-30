use super::*;

/// How the system prompt lists the tools (`prompt.toolsInventory`). `full` lists each tool with its
/// purpose, `compact` names the tools on one line, `omit` leaves the block out. Every tool's name and
/// description already reach the model in the request's tool schemas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolsInventory {
    Full,
    #[default]
    Compact,
    Omit,
}

impl ToolsInventory {
    pub fn name(self) -> &'static str {
        match self {
            ToolsInventory::Full => "full",
            ToolsInventory::Compact => "compact",
            ToolsInventory::Omit => "omit",
        }
    }
}

/// The `[prompt]` table: the values and flags every template gets, through
/// `frank_loader::template::Globals`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptSettings {
    pub user: String,
    /// The level every seat delegates at when its own `delegation` frontmatter names none.
    pub delegation: frank_types::Delegation,
    /// Whether the system prompt keeps its orchestration sections. `false` drops them (`prompt::ORCHESTRATION_SECTIONS`).
    pub orchestration: bool,
    /// Whether the system prompt lists the skills (the `<skills>` block). `false` leaves it out (`prompt::drop_disabled_sections`).
    pub skills: bool,
    /// How the `<tools>` block lists the tools: `full`, `compact` or `omit`.
    pub tools_inventory: ToolsInventory,
}

impl Settings {
    /// The template values and flags for a run, from `prompt`, `factory.enabled`, `research.online` and `research.priorArt`.
    pub fn template_globals(&self) -> frank_loader::template::Globals<'_> {
        let prompt = self.get::<PromptSettings>();
        frank_loader::template::Globals {
            user: &prompt.user,
            delegation: prompt.delegation.keeps_template(),
            lean: false,
            factory: self.get::<crate::factory::FactorySettings>().enabled,
            research_online: self.get::<crate::research::ResearchSettings>().online,
            prior_art_online: self.get::<crate::research::ResearchSettings>().prior_art,
        }
    }
}

impl PromptSettings {
    /// The level a seat file that names no `delegation` of its own runs at.
    pub fn default_level(&self) -> frank_types::Delegation {
        self.delegation
    }
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "prompt.user",
        category: Category::Skills,
        ty: SettingTy::Str,
        default: "the user",
        doc: "The name `{{user}}` fills in `SYSTEM_TEMPLATE.md`, role `brief.md` files and playbook skeletons.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "prompt.delegation",
        category: Category::Skills,
        ty: SettingTy::Enum(&["off", "swarm", "delegate", "orchestrate"]),
        default: "swarm",
        doc: "How far a seat delegates when its own `delegation` frontmatter names none: `off` spawns no children, `swarm` only read-only workers, `delegate` adds the writer and check seats, `orchestrate` adds the units. It also keeps `{{#if delegation}}…{{/if}}` blocks at every level above `off`. `frank factory on` makes the default `delegate`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "prompt.orchestration",
        category: Category::Skills,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the system prompt keeps its orchestration sections: `delegation`, `role_rules`, `generic_rules`, `playbooks`, `memory`, `plan` and `subagent_depth`. `false` drops them and leaves the rest of the prompt unchanged. A profile sets it under `[settings.prompt]`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "prompt.skills",
        category: Category::Skills,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the system prompt lists the skills (the `<skills>` block). `false` leaves that block out of the prompt. A profile sets it under `[settings.prompt]`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "prompt.toolsInventory",
        category: Category::Skills,
        ty: SettingTy::Enum(&["full", "compact", "omit"]),
        default: "compact",
        doc: "How the system prompt's `<tools>` block lists the tools: `full` gives each tool a line with its purpose, `compact` names them on one line, `omit` leaves the block out. Each tool's name and description also reach the model in the request's tool schemas. A profile sets it under `[settings.prompt]`.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let prompt = settings.get::<PromptSettings>();
    Some(match id {
        "prompt.user" => prompt.user.clone(),
        "prompt.delegation" => prompt.delegation.name().to_owned(),
        "prompt.orchestration" => prompt.orchestration.to_string(),
        "prompt.skills" => prompt.skills.to_string(),
        "prompt.toolsInventory" => prompt.tools_inventory.name().to_owned(),
        _ => return None,
    })
}

impl Group for PromptSettings {
    type Doc = Settings;
    const KEY: &'static str = "prompt";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# `{{user}}` in the system prompt template and the launch briefs.
user = "the user"
# The level a seat with no `delegation` of its own delegates at: off, swarm, delegate, orchestrate.
delegation = "swarm"
# Keep the orchestration sections (delegation, rules, playbooks, memory, plan, subagent depth). false drops them.
orchestration = true
# Keep the skills block that lists the skills in the system prompt. false leaves it out.
skills = true
# How the system prompt lists the tools in its `<tools>` block: full (a line per tool), compact (the names on one line), omit (no block).
toolsInventory = "compact"
"#;
}
