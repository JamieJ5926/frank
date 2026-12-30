/// The type of a settings key, as the registry names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingTy {
    Bool,
    Int,
    Float,
    Str,
    Path,
    Enum(&'static [&'static str]),
    List(&'static str),
    Table(&'static str),
    /// A theme name. Its values are the built-in themes plus the files in the agent directory's
    /// `themes/`, so the type is resolved where the chat lists them rather than in the registry.
    Themes,
}

impl SettingTy {
    /// The registry name of this type, as `frank config schema --json` prints it.
    pub fn name(self) -> &'static str {
        match self {
            SettingTy::Bool => "bool",
            SettingTy::Int => "integer",
            SettingTy::Float => "number",
            SettingTy::Str | SettingTy::Path => "string",
            SettingTy::Enum(_) => "enum",
            SettingTy::List(_) => "list",
            SettingTy::Table(_) => "table",
            SettingTy::Themes => "theme",
        }
    }
}

/// When a settings key's change takes effect after `/reload`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apply {
    /// In effect as soon as the reload returns.
    Live,
    /// Takes effect on the next turn.
    NextTurn,
    /// Read when the next agent is built, which a new session or a `task` child does, never in a
    /// running agent.
    NewAgent,
    /// Read only when the process starts.
    NewProcess,
}

/// The area a settings key belongs to. Declaration order is the print order of `frank config show`
/// and the heading order of the key table in `docs/settings.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
    Models,
    Chat,
    Appearance,
    Panel,
    Tools,
    Skills,
    Context,
    Sessions,
    Spend,
    Lanes,
    Extensions,
    Daemon,
    Build,
    Safety,
    Profiles,
    Keys,
}

impl Category {
    /// Every category, in print order.
    pub const ALL: [Category; 16] = [
        Self::Models,
        Self::Chat,
        Self::Appearance,
        Self::Panel,
        Self::Tools,
        Self::Skills,
        Self::Context,
        Self::Sessions,
        Self::Spend,
        Self::Lanes,
        Self::Extensions,
        Self::Daemon,
        Self::Build,
        Self::Safety,
        Self::Profiles,
        Self::Keys,
    ];

    /// The heading text, as `frank config show` and `docs/settings.md` print it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Models => "Models",
            Self::Chat => "Chat",
            Self::Appearance => "Appearance & motion",
            Self::Panel => "Panel",
            Self::Tools => "Tools",
            Self::Skills => "Skills & prompts",
            Self::Context => "Context & memory",
            Self::Sessions => "Sessions",
            Self::Spend => "Spend caps",
            Self::Lanes => "Lanes & subagents",
            Self::Extensions => "Extensions & MCP",
            Self::Daemon => "Daemon & devices",
            Self::Build => "Build & update",
            Self::Safety => "Safety & trust",
            Self::Profiles => "Profiles & roles",
            Self::Keys => "Keys & accounts",
        }
    }

    /// One line saying what the category holds.
    pub fn about(self) -> &'static str {
        match self {
            Self::Models => "Which model runs, the fallback chain, thinking, caching and timeouts.",
            Self::Chat => "The chat screen: steering, follow-up queueing, keywords, plan and goal.",
            Self::Appearance => {
                "Themes, the side panel's motion and the visual effects. A visual key can be changed and previewed in `/studio`."
            }
            Self::Panel => "The side panel: which tabs show and how they start.",
            Self::Tools => {
                "Built-in tools: shell, file reads, search, web, language servers and browsers."
            }
            Self::Skills => "Skills, prompt templates, playbooks and the curation of both.",
            Self::Context => {
                "How much context a turn carries, imports, memory, compaction and branch summaries."
            }
            Self::Sessions => {
                "Where session files live, their history, search, replay and metrics."
            }
            Self::Spend => "The day-wide model spend cap a request must fit under.",
            Self::Lanes => "Subagent lanes, the task tool, agent messaging and lane isolation.",
            Self::Extensions => "Extensions, their tools and hooks, MCP servers and evaluation.",
            Self::Daemon => {
                "The daemon, its reload, RPC and ACP transports, proxy, device slots and lane machines."
            }
            Self::Build => "The build queue, the land gate, repository lists and self-update.",
            Self::Safety => "Project trust, the sandbox and tool approvals.",
            Self::Profiles => "The active profile and the directory of roles.",
            Self::Keys => {
                "Credential directory, shell command timeout, accounts and secret masking."
            }
        }
    }
}

/// Whether a settings key is copied to a peer by `frank host update`.
///
/// A key is `Machine` when any of these holds, otherwise `Agent`:
/// - K1 place: it names a path, program, host, port or socket on one machine.
/// - K2 login: it is an account, a key or a login endpoint.
/// - K3 size: it says how much this machine can bear (slots, workers, memory, disk, niceness).
/// - K4 screen: it is the chat's look, the panel or the web page.
/// - K5 duty: it says what the daemon, build, update, landing, stores, trust or sandbox do on
///   that machine.
///
/// A key that names a model or account that exists only with this machine's logins is `Machine` (K2).
///
/// `Agent` keys say how an agent works. An update sends them, and never sends a `Machine` key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Agent,
    Machine,
}

impl Scope {
    /// The scope name `frank config show --json` prints for a key.
    pub fn name(self) -> &'static str {
        match self {
            Scope::Agent => "agent",
            Scope::Machine => "machine",
        }
    }
}

/// One settings key: its dotted id, the area it is grouped under, type, rendered default, and doc
/// from `docs/settings.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingMeta {
    pub id: &'static str,
    pub category: Category,
    pub ty: SettingTy,
    pub default: &'static str,
    pub doc: &'static str,
    pub project_settable: bool,
    pub apply: Apply,
    pub scope: Scope,
}
