use super::*;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExtensionsSettings {
    /// Whether TypeScript extensions load.
    pub ts: bool,
    /// Directories searched for TypeScript extensions, project-relative or absolute.
    pub ts_roots: Vec<String>,
    /// Extra directories whose `hooks/` folder holds file hooks, project-relative or absolute.
    pub hook_roots: Vec<String>,
    /// Tool name an extension registers, mapped to the agent-visible name it is offered under.
    pub ts_tools: BTreeMap<String, String>,
    /// Milliseconds one extension hook may run before it is abandoned.
    pub hook_timeout_ms: u64,
    /// The `bun` command that runs TypeScript extensions.
    pub bun: String,
    /// Directories holding Claude plugin folders, project-relative or absolute.
    #[serde(default)]
    pub claude_plugins: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EvalSettings {
    /// Whether the Python eval kernel starts. The kernel grants no tool by itself; its tools come from `python_tools`.
    pub python: bool,
    /// Whether the JavaScript eval kernel starts. The kernel grants no tool by itself; its tools come from `js_tools`.
    pub js: bool,
    /// Seconds one eval cell may run before it is interrupted.
    pub cell_timeout_secs: u64,
    /// Milliseconds an interrupted kernel gets to stop before it is killed.
    pub interrupt_escalation_ms: u64,
    /// Python interpreter path. Empty means discover one.
    pub python_interpreter: String,
    /// Tool name the Python kernel registers, mapped to the agent-visible name it is offered under.
    pub python_tools: BTreeMap<String, String>,
    /// Tool name the JavaScript kernel registers, mapped to the agent-visible name it is offered under.
    pub js_tools: BTreeMap<String, String>,
    /// The JavaScript runtime command. `bun` by default.
    pub js_runtime: String,
    /// Whether a lane's eval kernels are boxed while `sandbox.mode` is off. With it on, every kernel is.
    pub lane_sandbox: bool,
}

const EXTENSIONS_ROWS: &[SettingMeta] = ROWS.split_at(7).0;
const EVAL_ROWS: &[SettingMeta] = ROWS.split_at(7).1;

impl Group for ExtensionsSettings {
    type Doc = Settings;
    const KEY: &'static str = "extensions";
    const ROWS: &'static [SettingMeta] = EXTENSIONS_ROWS;
    const DEFAULTS: &'static str = r#"# TypeScript extensions run in a bun host. `tsRoots` lists the project-relative directories
# searched for them; `<agent dir>/extensions` is searched too, always, and is not listed here.
# `hookTimeoutMs` must be at least 1; zero fails the settings load.
ts = true
tsRoots = [".frank/extensions"]
# Extra file-hook roots; `<agent dir>` and a trusted project's working directory are always read.
hookRoots = []
tsTools = {"*" = "*"}
hookTimeoutMs = 30000
bun = "bun"
claudePlugins = []
"#;
}

impl Group for EvalSettings {
    type Doc = Settings;
    const KEY: &'static str = "eval";
    const ROWS: &'static [SettingMeta] = EVAL_ROWS;
    const DEFAULTS: &'static str = r#"# Eval kernels start by default; a missing interpreter disables only that kernel. `pythonTools` and `jsTools` separately expose the kernels' own tools by name.
# `cellTimeoutSecs` must be at least 1; zero fails the settings load.
python = true
js = true
cellTimeoutSecs = 300
interruptEscalationMs = 5000
pythonInterpreter = ""
pythonTools = {}
jsTools = {}
jsRuntime = "bun"
laneSandbox = false
"#;
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "extensions.ts",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether TypeScript extensions load. On by default. The host starts only when this is true and `extensions.tsRoots`, with `<agent dir>/extensions` always searched, keeps at least one existing directory. With none it starts nothing and prints nothing. With a root that holds files but no `extensions.bun` on PATH it prints one notice and the run goes on without it; a root with no files prints nothing.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "extensions.tsRoots",
        category: Category::Extensions,
        ty: SettingTy::List("str"),
        default: r#"[".frank/extensions"]"#,
        doc: "Directories searched for TypeScript extensions, relative to the project or absolute. `<agent dir>/extensions` is searched too, always, whatever this list holds; that entry is not stored here.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "extensions.hookRoots",
        category: Category::Extensions,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Extra directories whose `hooks/` folder holds file hooks, absolute, `~/`-relative or relative to the working directory. `<agent dir>` and, for a trusted project with a project config directory, the working directory are always read; this list adds to them.",
        project_settable: false,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "extensions.tsTools",
        category: Category::Extensions,
        ty: SettingTy::Table("str"),
        default: r#"{"*" = "*"}"#,
        doc: "The TypeScript host's `frank.tools`: the pi tool name an extension registers, mapped to the name agents see. The default maps `*` to `*`, offering every tool a TS extension registers under its own name. A tool an extension lists but this table does not name reaches no agent.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "extensions.hookTimeoutMs",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "30000",
        doc: "Milliseconds one extension hook may run before it times out, and the same budget bounds one file hook. Must be at least 1; `0` fails the settings load.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "extensions.bun",
        category: Category::Extensions,
        ty: SettingTy::Str,
        default: "bun",
        doc: "The `bun` command that runs TypeScript extensions.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "extensions.claudePlugins",
        category: Category::Extensions,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Directories holding Claude plugin folders, relative to the project or absolute. A directory that is itself a plugin (it holds `.claude-plugin/plugin.json`) is read as one, and otherwise each child directory that is a plugin is read. A plugin's `skills/`, `commands/` and `agents/` become resource roots and its `hooks/hooks.json` command hooks run on `PreToolUse` and `PostToolUse`.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "eval.python",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the Python eval kernel starts. A started kernel backs the `eval` tool's `py` language. A missing interpreter prints one notice and disables only this kernel. `eval.pythonTools` separately exposes the kernel's own `python` tool by name.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "eval.js",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the JavaScript eval kernel starts. A started kernel backs the `eval` tool's `js` language. A missing `eval.jsRuntime` prints one notice at open when `eval.jsTools` grants its own tool, and otherwise its first `js` cell says so; it disables only this kernel. `eval.jsTools` separately exposes the kernel's own `js` tool by name.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "eval.cellTimeoutSecs",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds one eval cell may run before it is interrupted. Must be at least 1; `0` fails the settings load.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "eval.interruptEscalationMs",
        category: Category::Extensions,
        ty: SettingTy::Int,
        default: "5000",
        doc: "Milliseconds an interrupted eval kernel gets to stop before it is killed.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "eval.pythonInterpreter",
        category: Category::Extensions,
        ty: SettingTy::Str,
        default: "",
        doc: "Python interpreter the Python eval kernel runs. Empty means discover one: `VIRTUAL_ENV`, `CONDA_PREFIX`, then `.venv` and `venv` in the working directory (only in a trusted project), then `python` and `python3` on PATH. A set value expands `~`, and a relative value is taken from the working directory.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "eval.pythonTools",
        category: Category::Extensions,
        ty: SettingTy::Table("str"),
        default: "{}",
        doc: "The Python eval tool's name, mapped to the name agents see. Empty means the tool is offered under no name, so it reaches no agent.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "eval.jsTools",
        category: Category::Extensions,
        ty: SettingTy::Table("str"),
        default: "{}",
        doc: "The JavaScript eval tool's name, mapped to the name agents see. Empty means the tool is offered under no name, so it reaches no agent.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "eval.jsRuntime",
        category: Category::Extensions,
        ty: SettingTy::Str,
        default: "bun",
        doc: "The JavaScript runtime command the JavaScript eval kernel runs.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "eval.laneSandbox",
        category: Category::Extensions,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Boxes a lane's eval kernels when `sandbox.mode` is `off`: they then write only the lane's folder and reach no network, while its `bash` stays unboxed. With `sandbox.mode` on, every eval kernel, the root chat's included, runs in the box `bash` gets, and this key is not read.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let ext = settings.get::<ExtensionsSettings>();
    let eval = settings.get::<EvalSettings>();
    Some(match id {
        "extensions.ts" => ext.ts.to_string(),
        "extensions.tsRoots" => ext.ts_roots.join(","),
        "extensions.hookRoots" => ext.hook_roots.join(","),
        "extensions.tsTools" => json_map(&ext.ts_tools),
        "extensions.hookTimeoutMs" => ext.hook_timeout_ms.to_string(),
        "extensions.bun" => ext.bun.clone(),
        "extensions.claudePlugins" => ext.claude_plugins.join(","),
        "eval.python" => eval.python.to_string(),
        "eval.js" => eval.js.to_string(),
        "eval.cellTimeoutSecs" => eval.cell_timeout_secs.to_string(),
        "eval.interruptEscalationMs" => eval.interrupt_escalation_ms.to_string(),
        "eval.pythonInterpreter" => eval.python_interpreter.clone(),
        "eval.pythonTools" => json_map(&eval.python_tools),
        "eval.jsTools" => json_map(&eval.js_tools),
        "eval.jsRuntime" => eval.js_runtime.clone(),
        "eval.laneSandbox" => eval.lane_sandbox.to_string(),
        _ => return None,
    })
}
