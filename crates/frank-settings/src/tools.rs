use super::*;

/// How an agent works (`tools.workMode`): `tools` leans on the dedicated tools, `eval` on one
/// `eval` cell per multi-step job, `measure` picks per job and reports the cost. The block lands in
/// every run's prompt, so the wording names no seat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkMode {
    #[default]
    Tools,
    Eval,
    Measure,
}

impl WorkMode {
    pub fn name(self) -> &'static str {
        match self {
            WorkMode::Tools => "tools",
            WorkMode::Eval => "eval",
            WorkMode::Measure => "measure",
        }
    }
}

/// The `[tools]` table of the settings layers: the gate every tool listing and call passes, the
/// paths reads may reach outside the cwd, and the seat names that resolve to read-only scope.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolsSettings {
    pub approval_mode: frank_types::ApprovalMode,
    pub approval: BTreeMap<String, frank_types::ApprovalPolicy>,
    /// Named roots a seat's `name(glob)` tool scope resolves its globs under, root name to absolute directory.
    pub write_scope_roots: BTreeMap<String, String>,
    /// `all`, `read-only` or `none`; `--allow` wins for one run.
    pub allow: String,
    /// Built-in tool names this run never lists and never runs, under every policy. A name no tool
    /// carries matches nothing: a deny entry for a deleted or misspelt tool denies nothing and the
    /// run goes on.
    pub deny: Vec<String>,
    /// Most bytes one `grep` call reads from files before it stops with partial results.
    pub grep_max_read_bytes: std::num::NonZeroUsize,
    /// Most `find` and `grep` directory walks running at once in the process.
    pub walk_concurrency: std::num::NonZeroUsize,
    /// Seconds one `find` or `grep` walk may run before it stops with partial results.
    pub walk_deadline_secs: std::num::NonZeroU64,
    /// Directories `read` may open outside the cwd. The literal `any` restores any absolute path,
    /// and any other list refuses an outside path that is under none of them.
    pub read_roots: Vec<String>,
    /// Seat names whose children are cut to the read-only tools their seat file lists.
    pub reader_roles: Vec<String>,
    /// Built-in tool names whose schema is not sent with each request. The tool stays listed in the
    /// prompt with its one-line summary, its docs and schema come from `read fr://<name>`, and it
    /// runs from `write`, which reaches it by name too. `read` and `write` are never lazy, because
    /// they carry that transport.
    pub lazy: Vec<String>,
    /// Tools a lane defers on top of `lazy`; the root chat and one-shot runs ignore it. An entry is
    /// a tool name, or a prefix that starts with `mcp__` and ends with `__`.
    pub lane_lazy: Vec<String>,
    /// The machine `bash`, `read`, `write`, `edit` and `find` run on: `local`, or `ssh:user@host`.
    pub host: String,
    /// The guest directory that stands in for the run's working directory on an ssh host.
    pub host_dir: String,
    /// Whether a turn whose prompt asked for work and whose reply called no tool gets one system-interrupt naming the tool to call.
    pub redirect_without_tool: bool,
    /// The longest prompt, in lines, that the tool-use check reads as typed. A longer prompt, or one with a pasted line, is read at its first and last clause only.
    pub redirect_max_lines: usize,
    /// The most words a prompt read as typed may have.
    pub redirect_max_words: usize,
    /// The longest cycle of tool calls, in calls, that the repeat reminder looks for. 0 or 1 turns cycles off.
    pub repeat_cycle_longest: usize,
    /// How an agent works: dedicated tools first (`tools`), one `eval` cell per job (`eval`), or per-job with a cost report (`measure`). The prompt carries the block for it in every run.
    pub work_mode: WorkMode,
    /// `tools.read.host`, the override for one tool. Empty inherits `tools.host`.
    pub read: ToolHostOverride,
    /// `tools.write.host`.
    pub write: ToolHostOverride,
    /// `tools.edit.host`.
    pub edit: ToolHostOverride,
    /// `tools.find.host`.
    pub find: ToolHostOverride,
    /// `tools.bash.host`.
    pub bash: ToolHostOverride,
}

/// One tool's `host` key. Empty inherits `tools.host`.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolHostOverride {
    #[serde(default)]
    pub host: String,
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "tools.approvalMode",
        category: Category::Safety,
        ty: SettingTy::Enum(&["always-ask", "write", "project", "yolo"]),
        default: "project",
        doc: "Approval mode for tools. `project`, the default, runs work inside the project folder with no question and asks before a write outside it, a mass delete, publishing or sending, or network use. An approved call that leaves the project runs without the OS box. With the box off, `project` asks before each `bash` and `eval` call. `write` auto-approves reads and file writes and asks before every execution-tier call (bash and the extension tools). `always-ask` asks before every tool that can touch anything outside the session. `yolo` auto-approves every call. Explicit safety rules, per-tool policies and `protectedPaths` in the deny file still apply.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.approval",
        category: Category::Safety,
        ty: SettingTy::Table("str"),
        default: "{}",
        doc: "Per-tool approval policies: allow, deny, or prompt.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.writeScopeRoots",
        category: Category::Tools,
        ty: SettingTy::Table("str"),
        default: "{scratch = \"/tmp/frank-verify\"}",
        doc: "Named roots a seat's `name(glob)` tool scope resolves its globs under: each key is a root name and each value an absolute directory. The default maps `scratch` to `/tmp/frank-verify` for the verifier seat's `write(scratch/**)`; override it per machine.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.allow",
        category: Category::Tools,
        ty: SettingTy::Enum(&["all", "read-only", "none"]),
        default: "all",
        doc: "The gate every built-in tool listing and call passes: `all`, `read-only` (only read, grep, find and ls are offered to the model and run) or `none` (no tool is offered). A name in `tools.deny` is never offered. A call that names a refused tool answers `tool denied by the deny list (tools.deny): <name>` or `tool not in the allowed tools (tools.allow or --allow): <name>`. `--allow` wins for one run.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.deny",
        category: Category::Tools,
        ty: SettingTy::List("tool name"),
        default: "[]",
        doc: "Tool names this run neither lists nor runs. A deny entry beats the allow policy, so `write` here denies a write under `tools.allow = \"all\"`. A name no tool carries matches nothing: a deny entry for a deleted or misspelt tool denies nothing and the run goes on.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.grepMaxReadBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "268435456",
        doc: "Most bytes one `grep` call reads from files, at least 1; a binary file counts only what is read before its first NUL byte. At the limit the search stops, returns the matches found so far and says the results are partial.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.walkConcurrency",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "2",
        doc: "Most `find` and `grep` directory walks running at once across the whole process, at least 1; further calls wait. The value is read when the process starts, so a change applies after a daemon restart. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.walkDeadlineSecs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "30",
        doc: "Wall-clock seconds one `find` or `grep` walk may run after it gets a slot, at least 1; it then returns partial results with a notice naming this key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.readRoots",
        category: Category::Tools,
        ty: SettingTy::List("path"),
        default: "[]",
        doc: "Directories `read` may open outside the working directory. Empty leaves any absolute path readable, as pi's `read` does; the literal `any` also restores it. A non-empty list refuses every outside path not under one of them. `--read-root` adds one for a run, and `~/` expands.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.readerRoles",
        category: Category::Tools,
        ty: SettingTy::List("seat name"),
        default: "[\"narrow-reader\",\"watcher\",\"flake-triager\"]",
        doc: "Seat names whose task children are cut to the read-only tools: the seat's own tool list (else the default tools) is intersected with read, grep, find, ls and yield, so a reader never gets a write tool whatever its seat file lists and never gets a read tool the file leaves out. A reader also gets no extension or MCP tool. Reviewer and reviewer-fast are not in the default reader set: a review runs the done-when on the built binary, which needs bash, and the cut removes bash. Explorer and researcher are not in it either. Add a project's own reader seat here when it must be restricted.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.lazy",
        category: Category::Tools,
        ty: SettingTy::List("tool name"),
        default: "[\"ast_grep\",\"history_search\",\"hub\",\"lsp\",\"web_search\",\"memory\",\"board_update\",\"board_add\",\"board_claim\",\"board_list\",\"github\",\"browser_read\"]",
        doc: "Tools whose schema is not sent with each request. A name is a built-in tool or an extension tool. Each stays in the prompt's tool list with its one-line summary marked `(device)`, `read fr://` lists the devices, `read fr://<name>` gives one tool's docs and schema, and `write` to a `fr://<name>` path with the arguments as a JSON object in `content` runs it. A direct call to the name also runs it, so nothing is lost but the round trip. An extension name is mounted when the run is granted that tool; otherwise it does nothing. `read` and `write` are never lazy because they carry that transport, and a run without `write` (a read-only run) sends every schema. The default is the tools the user's sessions call least often, so the ones a coding session reaches for keep their schema.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.laneLazy",
        category: Category::Tools,
        ty: SettingTy::List("tool name"),
        default: "[\"board_update\",\"board_add\",\"board_claim\",\"board_list\",\"memory\",\"ast_grep\"]",
        doc: "Tools a lane defers on top of `tools.lazy`; the root chat and one-shot runs ignore it. An entry is a tool name, or an MCP prefix that starts with `mcp__` and ends with `__` (`mcp__` for every MCP tool, `mcp__grep__` for one server). A deferred tool stays named in the prompt and is reached by `read fr://<name>`, then `write` to `fr://<name>` or a direct call. A lane's tools list never changes mid-session, so `load_tools` answers with the docs there, and a lane resumed from a session that already sent a schema keeps sending it. A run without `write` sends every schema.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.workMode",
        category: Category::Tools,
        ty: SettingTy::Enum(&["tools", "eval", "measure"]),
        default: "tools",
        doc: "How an agent works: `tools` uses `read`, `grep`, `find` and `bash` for anything a tool owns and `eval` only for a loop over many records; `eval` carries any multi-step read, count, aggregation or file sweep in one `eval` cell; `measure` is neither default and picks per job, saying which in one line beforehand and reporting turns, tokens and wall time afterwards. The value selects which block the system prompt carries, in every run: `eval` is an extension device, not a built-in, so the `eval` and `measure` blocks only make sense once that extension is mounted and a run has `eval` among its tools.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.host",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "local",
        doc: "Where `bash`, `read`, `write`, `edit` and `find` do their work: `local` on this machine, or `ssh:user@host` on a guest. An ssh host runs every one of those tools' file operations and commands through one ssh, the same transport `bash` uses for a `user@host:/path` cwd, and `tools.hostDir` says which guest directory stands in for the working directory. A tool's own `tools.<name>.host` overrides it. The macOS sandbox and `tools.readRoots` judge local paths only, so neither applies on a guest. Background `bash` jobs and `pty` runs are local only, and a call that asks for one on a guest is refused. Source: deepseek-harness `packages/ssh/fs-ssh/src/index.ts`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.hostDir",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "The guest directory that stands in for the run's working directory when a tool runs on ssh, as an absolute path on the guest. A relative path a tool is given resolves under it and an absolute one is taken as a guest path. Required once `tools.host` or a `tools.<name>.host` names a guest; ignored when every tool is local.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.redirectWithoutTool",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "true",
        doc: "When a turn whose prompt asked for work ends with no tool call, the model gets one system-interrupt naming the tool the request routes to and the run goes on. A second turn that still calls no tool ends the run with its reply.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.redirectMaxLines",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "3",
        doc: "The longest prompt, in lines, that the tool-use check reads as typed. A longer prompt, or one with a line that reads as pasted output (a timestamp, an ellipsis run, a key: value pair, a commit hash), is read at its first and last clause only.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.redirectMaxWords",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "60",
        doc: "The most words a prompt read as typed may have. A longer prompt is read at its first and last clause only.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.repeatCycleLongest",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "4",
        doc: "The longest cycle of tool calls, in calls, that the repeat reminder looks for: when the model goes round the same 2 to this many calls with the same arguments and the same results, and the number of full rounds is in `loop.repeatToolCallThresholds`, it gets a reminder that names the calls and the rounds. A call whose result changed breaks the cycle. 0 or 1 turns cycles off; one call repeated back to back is still reminded. Nothing is blocked.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "tools.read.host",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Where `read` runs: `local`, `ssh:user@host`, or empty to inherit `tools.host`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.write.host",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Where `write` runs: `local`, `ssh:user@host`, or empty to inherit `tools.host`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.edit.host",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Where `edit` runs: `local`, `ssh:user@host`, or empty to inherit `tools.host`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.find.host",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Where `find` runs: `local`, `ssh:user@host`, or empty to inherit `tools.host`. A guest search walks the guest's directories through `ls`, so it does not read `.gitignore` files the way a local walk does.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "tools.bash.host",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Where `bash` runs: `local`, `ssh:user@host`, or empty to inherit `tools.host`. A call's own `user@host:/path` cwd wins over both, and `bash.remote.cwd` still names the default guest directory for a call that omits one.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "tools.approvalMode" => match settings.get::<ToolsSettings>().approval_mode {
            frank_types::ApprovalMode::AlwaysAsk => "always-ask",
            frank_types::ApprovalMode::Write => "write",
            frank_types::ApprovalMode::Project => "project",
            frank_types::ApprovalMode::Yolo => "yolo",
        }
        .to_owned(),
        "tools.approval" => format!("{:?}", settings.get::<ToolsSettings>().approval),
        "tools.writeScopeRoots" => format!("{:?}", settings.get::<ToolsSettings>().write_scope_roots),
        "tools.allow" => settings.get::<ToolsSettings>().allow.clone(),
        "tools.deny" => settings.get::<ToolsSettings>().deny.join(","),
        "tools.grepMaxReadBytes" => settings
            .get::<ToolsSettings>()
            .grep_max_read_bytes
            .to_string(),
        "tools.walkConcurrency" => settings.get::<ToolsSettings>().walk_concurrency.to_string(),
        "tools.walkDeadlineSecs" => settings.get::<ToolsSettings>().walk_deadline_secs.to_string(),
        "tools.readRoots" => settings.get::<ToolsSettings>().read_roots.join(","),
        "tools.readerRoles" => settings.get::<ToolsSettings>().reader_roles.join(","),
        "tools.lazy" => settings.get::<ToolsSettings>().lazy.join(","),
        "tools.laneLazy" => settings.get::<ToolsSettings>().lane_lazy.join(","),
        "tools.redirectWithoutTool" => settings.get::<ToolsSettings>().redirect_without_tool.to_string(),
        "tools.redirectMaxLines" => settings.get::<ToolsSettings>().redirect_max_lines.to_string(),
        "tools.redirectMaxWords" => settings.get::<ToolsSettings>().redirect_max_words.to_string(),
        "tools.repeatCycleLongest" => settings.get::<ToolsSettings>().repeat_cycle_longest.to_string(),
        "tools.workMode" => settings.get::<ToolsSettings>().work_mode.name().to_string(),
        "tools.host" => settings.get::<ToolsSettings>().host.clone(),
        "tools.hostDir" => settings.get::<ToolsSettings>().host_dir.clone(),
        "tools.read.host" => settings.get::<ToolsSettings>().read.host.clone(),
        "tools.write.host" => settings.get::<ToolsSettings>().write.host.clone(),
        "tools.edit.host" => settings.get::<ToolsSettings>().edit.host.clone(),
        "tools.find.host" => settings.get::<ToolsSettings>().find.host.clone(),
        "tools.bash.host" => settings.get::<ToolsSettings>().bash.host.clone(),
        _ => return None,
    })
}

impl Group for ToolsSettings {
    type Doc = Settings;
    const KEY: &'static str = "tools";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The tool gate: every built-in tool is listed and called through it. `deny` beats `allow`.
# `readRoots` empty leaves any absolute path readable, as pi's read does; `any` says so outright.
# Reviewer and reviewer-fast are intentionally outside this default: a review runs the done-when, which needs bash the cut removes. Diagnose is outside it too: it reproduces the symptom in a shell. So are explorer and researcher.
# `readerRoles` names seats whose task children are cut to the read-only tools their seat lists (old Frank's role list).
# `lazy` keeps a tool's schema out of every request: the prompt lists its one-line summary marked
# `(device)`, `read fr://<name>` prints its docs and arguments, and `write` to `fr://<name>` with
# the arguments as a JSON object in `content` runs it. A name is a built-in tool or an extension
# tool; an extension name is mounted when the run is granted that tool, and does nothing otherwise.
# The default set is the least called tools in the user's sessions, so a coding session keeps the
# schema of the tools it reaches for first.
# `laneLazy` defers more tools in lanes only, on top of `lazy`; the root chat and one-shot runs
# ignore it. An entry is a tool name, or an MCP prefix: `mcp__` for every MCP tool, `mcp__grep__`
# for one server.
approvalMode = "project"
approval = {}
writeScopeRoots = { scratch = "/tmp/frank-verify" }
allow = "all"
deny = []
# Most bytes one grep call reads from files; past it the results are partial and say so.
grepMaxReadBytes = 268435456
# Most find and grep directory walks running at once in the process; further calls wait. Read at the first walk.
walkConcurrency = 2
# Seconds one find or grep walk may run after it gets a slot; past it the results are partial and say so.
walkDeadlineSecs = 30
readRoots = []
readerRoles = ["narrow-reader", "watcher", "flake-triager"]
lazy = ["ast_grep", "history_search", "hub", "lsp", "web_search", "memory", "board_update", "board_add", "board_claim", "board_list", "github", "browser_read"]
laneLazy = ["board_update", "board_add", "board_claim", "board_list", "memory", "ast_grep"]
redirectWithoutTool = true
# A prompt longer than either of these, or with a line that reads as pasted output, is read at its first and last clause only.
redirectMaxLines = 3
redirectMaxWords = 60
# The longest cycle of tool calls the repeat reminder looks for; 0 or 1 turns cycles off.
repeatCycleLongest = 4
# How an agent works: tools, eval, or measure. The system prompt carries the block for it in every run.
workMode = "tools"
# local, or ssh:user@host. hostDir is the guest directory that stands in for the working
# directory, and is required once any tool runs on ssh.
host = "local"
hostDir = ""

[read]
host = ""

[write]
host = ""

[edit]
host = ""

[find]
host = ""

[bash]
host = ""
"#;
}
