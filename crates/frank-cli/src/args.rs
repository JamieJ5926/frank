use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use frank_diagnostics::usage::TimeBound;
use frank_runtime::overrides::ToolSelection;
use frank_settings::chat::TuiMode;
use frank_tool_api::dispatch::ToolAllow;

pub use crate::models_args::ModelsCmd;
use frank_types::ThinkingLevel;

use crate::bench_args::BenchArgs;
use crate::build_args::BuildCmd;
use crate::factory_args::FactoryCmd;
use crate::commands::balance::BalanceCmd;
use crate::ext_args::ExtCmd;
use crate::gate_args::GateArgs;
use crate::mcp_args::McpCmd;
use crate::orch_args::OrchArgs;
use crate::plugin_args::PluginCmd;
use crate::replay_args::ReplayArgs;
use crate::session_args::SessionCmd;
use crate::task_args::TaskArgs;
use crate::ttft_args::TtftArgs;
use crate::update_args::UpdateArgs;

/// Frank, a coding agent.
#[derive(Debug, Parser)]
#[command(name = "frank", disable_version_flag = true, args_override_self = true)]
pub struct Args {
    /// Print the version and exit.
    #[arg(short = 'V', visible_short_alias = 'v', long = "version")]
    pub version: bool,
    /// Send a message, print the reply, and exit. Without a value the message comes from stdin, @file arguments or a positional message.
    #[arg(short = 'p', long = "print", value_name = "MESSAGE", num_args = 0..=1, default_missing_value = "")]
    pub print: Option<String>,
    /// Include thinking blocks in text print output.
    #[arg(long = "print-thoughts")]
    pub print_thoughts: bool,
    /// Output mode: text or json.
    #[arg(long, value_enum, default_value_t = Mode::Text)]
    pub mode: Mode,
    /// Catalog row to use. It wins over the `chain` setting; without it, `chain` names the route,
    /// else `defaultModel` comes from the settings files, else from assets/config/app.toml.
    #[arg(long, value_name = "ID")]
    pub model: Option<String>,
    /// Account label from `<agent_dir>/accounts.toml` or an `authDir` login file that serves the first request. Failover
    /// moves to the row's other accounts, then to the next chain step.
    #[arg(long, value_name = "LABEL")]
    pub account: Option<String>,
    /// Trust this project: read its `settings.toml`, `SYSTEM.md`, `roles/root/`, `mcp.json`,
    /// `skills` and `prompts` folders.
    #[arg(short = 'a', long, global = true, conflicts_with = "no_approve")]
    pub approve: bool,
    /// Do not trust this project: ignore its `settings.toml`, `SYSTEM.md`, `roles/root/`,
    /// `mcp.json`, `skills` and `prompts` folders.
    #[arg(long, global = true)]
    pub no_approve: bool,
    /// Thinking level for this run, over a resumed session's saved level.
    #[arg(long, value_name = "LEVEL", value_parser = thinking_level)]
    pub thinking: Option<ThinkingLevel>,
    #[command(flatten)]
    pub prewalk: crate::prewalk_args::PrewalkArgs,
    /// Provider to look up a bare --model id under. Requires --model.
    #[arg(long, value_name = "NAME", requires = "model")]
    pub provider: Option<String>,
    /// Debug logging for this run: its debug lines go to the daemon log, and stderr names that file at start.
    #[arg(long = "verbose")]
    pub verbose: bool,
    /// System prompt text, or a path to a file whose text replaces the preamble, tools and rules sections.
    #[arg(long = "system-prompt", value_name = "TEXT")]
    pub system_prompt: Option<String>,
    /// Text, or a path to a file, appended to the system prompt in place of the root addendum
    /// (`roles/root/append.md`). May be repeated.
    #[arg(long = "append-system-prompt", value_name = "TEXT")]
    pub append_system_prompt: Vec<String>,
    /// Disable every tool, MCP tools included. The short form is -nt.
    #[arg(long = "no-tools")]
    pub no_tools: bool,
    /// Disable the built-in tools; MCP tools stay enabled. The short form is -nbt.
    #[arg(long = "no-builtin-tools")]
    pub no_builtin_tools: bool,
    /// Run without MCP servers; built-in tools stay on.
    #[arg(long = "no-mcp")]
    pub no_mcp: bool,
    /// Do not load AGENTS.md or other project context files into the system prompt.
    #[arg(long = "no-context-files")]
    pub no_context_files: bool,
    /// Do not load skills for this run. The short form is -ns.
    #[arg(long = "no-skills")]
    pub no_skills: bool,
    /// Do not load prompt templates for this run. The short form is -np.
    #[arg(long = "no-prompt-templates")]
    pub no_prompt_templates: bool,
    /// Do not load themes for this run; the chat uses the built-in look. There is no short form.
    #[arg(long = "no-themes")]
    pub no_themes: bool,
    /// Do not load TypeScript extensions for this run (sets extensions.ts false). The short form is -ne.
    #[arg(long = "no-extensions")]
    pub no_extensions: bool,
    /// Comma-separated names of the built-in tools to enable, replacing defaultTools.
    #[arg(
        short = 't',
        long,
        value_name = "NAMES",
        value_delimiter = ',',
        allow_hyphen_values = true
    )]
    pub tools: Vec<String>,
    /// Comma-separated built-in tool names to remove after --tools or defaultTools. The short form is -xt.
    #[arg(
        long = "exclude-tools",
        value_name = "NAMES",
        value_delimiter = ',',
        allow_hyphen_values = true
    )]
    pub exclude_tools: Vec<String>,
    /// Tool policy for this run: all, read-only, none, or a comma list of built-in tool names such as `read,grep`. Wins over tools.allow; tools.deny still applies.
    #[arg(long, value_name = "POLICY", value_parser = tool_allow, conflicts_with = "read_only")]
    pub allow: Option<ToolAllow>,
    /// Offer only read, grep, find and ls. Shorthand for `--allow read-only`.
    #[arg(long)]
    pub read_only: bool,
    /// Restrict what the `read` tool may open outside the working directory to DIR, or `any` for the open scope.
    /// Repeatable; adds to `tools.readRoots`.
    #[arg(long = "read-root", value_name = "DIR")]
    pub read_roots: Vec<String>,
    /// Override `tools.approvalMode` for this run.
    #[arg(long = "approval-mode", value_name = "MODE", value_parser = ["always-ask", "write", "project", "yolo"])]
    pub approval_mode: Option<String>,
    /// Internal handoff from the daemon's read-only lane worker launcher.
    #[arg(long, hide = true, requires = "print", value_parser = worker_approvals)]
    pub worker_approvals: Option<(frank_lanes::children::ApprovalTarget, String)>,
    /// Connect `frank daemon ps` and `frank daemon attach` to this endpoint instead of the local
    /// socket: `tcp://IP:PORT`, the daemon's `daemon.listen` address.
    #[arg(long, global = true, value_name = "URL")]
    pub endpoint: Option<String>,
    /// Use this API key for the provider this run resolves, in place of the row's credential. The key is held in memory, never written to a file or printed.
    #[arg(long = "api-key", value_name = "KEY")]
    pub api_key: Option<String>,
    /// Continue the most recent session in the session directory.
    #[arg(short = 'c', long = "continue")]
    pub continue_session: bool,
    /// Open the session picker before the chat starts, to choose the session to resume.
    #[arg(short = 'r', long = "resume", conflicts_with_all = ["session", "continue_session", "fork", "no_session", "name", "print"])]
    pub resume: bool,
    /// Serve the read-only side panel from the chat screen at `panel.listen`, and print its URL
    /// once at startup.
    #[arg(long, conflicts_with = "print")]
    pub panel: bool,
    /// Run one sidebar tab full-screen in this process, fed by the daemon; `q` exits.
    #[arg(long, value_name = "NAME")]
    pub tab: Option<String>,
    /// Use a session file, or the session with this id or id prefix.
    #[arg(long = "session", value_name = "PATH|ID")]
    pub session: Option<String>,
    /// Name this session: writes a `session_info` entry holding NAME, as `/name NAME` does.
    #[arg(long = "name", short = 'n', visible_alias = "title", value_name = "NAME", value_parser = session_name)]
    pub name: Option<String>,
    /// Fork a session file or id into a new session.
    #[arg(long = "fork", value_name = "PATH|ID", conflicts_with_all = ["session", "continue_session", "no_session"])]
    pub fork: Option<String>,
    /// Directory for session storage and lookup. Defaults to sessions under the agent dir.
    #[arg(long = "session-dir", value_name = "DIR")]
    pub session_dir: Option<PathBuf>,
    /// Don't save this session.
    #[arg(long = "no-session", conflicts_with_all = ["continue_session", "session"])]
    pub no_session: bool,
    /// Open the session with this exact id, or create a new one with this id when none has it.
    #[arg(long = "session-id", value_name = "ID", conflicts_with_all = ["session", "continue_session", "resume", "fork", "no_session"])]
    pub session_id: Option<String>,
    /// Write a session file as a standalone HTML viewer. OUT defaults to the `exportHtmlName` name
    /// in the working directory.
    #[arg(long = "export", value_names = ["PATH", "OUT"], num_args = 1..=2)]
    pub export: Option<Vec<PathBuf>>,
    /// Report whether this binary supports CAPABILITY, then exit.
    #[arg(long = "supports", value_name = "CAPABILITY")]
    pub supports: Option<String>,
    /// Stop the session after a positive duration in seconds, or with an s, m, or h suffix.
    #[arg(long = "max-time", value_name = "DURATION", value_parser = max_time)]
    pub max_time: Option<std::time::Duration>,
    /// Enable a read-only advisor for this run.
    #[arg(long)]
    pub advisor: bool,
    /// Start in plan mode: read-only tools plus the plan instruction, as `/plan`.
    #[arg(long)]
    pub plan: bool,
    /// In text print mode, plan with read-only tools and then execute the plan.
    #[arg(long)]
    pub plan_yolo: bool,
    /// Model for the execution turn of --plan-yolo. Defaults to the planning model.
    #[arg(long, requires = "plan_yolo", value_name = "ID")]
    pub plan_yolo_into: Option<String>,
    /// Speed or cost dial for --plan-yolo's execution turn; overrides `plan.dial`.
    #[arg(long, requires = "plan_yolo", value_name = "DIAL", value_parser = ["speed", "cost"])]
    pub dial: Option<String>,
    /// In text print mode, work on this objective as a goal: bounded rounds, each ending in a
    /// handoff that is checked before the next round starts. `goal.maxRounds` and
    /// `goal.maxTurnsPerRound` set the bounds.
    #[arg(long, value_name = "OBJECTIVE", conflicts_with = "plan_yolo")]
    pub goal: Option<String>,
    /// Comma list of model patterns that replaces `enabledModels` for this run: the same list the Ctrl+P cycle uses (settings.md enabledModels).
    #[arg(long = "models", value_name = "PATTERNS", value_delimiter = ',')]
    pub models: Vec<String>,
    /// Screen the chat takes for this run: regular or fullscreen. Over the `chat.tuiMode` setting.
    #[arg(long = "tui-mode", value_name = "MODE", value_parser = tui_mode_name)]
    pub tui_mode: Option<TuiMode>,
    /// List the catalog rows, fuzzy-filtered by PATTERN, and exit without calling a model.
    #[arg(long = "list-models", value_name = "PATTERN", num_args = 0..=1, default_missing_value = "")]
    pub list_models: Option<String>,
    /// Skip startup network operations: MCP servers do not connect.
    #[arg(long)]
    pub offline: bool,
    /// Run on built-in settings and the slim profile from the seed directory. Every settings file and profile
    /// folder is ignored, so a broken one cannot stop this run.
    #[arg(long)]
    pub safe: bool,
    /// With `--safe`, run the profile the last clean launch recorded in place of `slim`.
    #[arg(long = "last-good", requires = "safe")]
    pub last_good: bool,
    /// Draw the chat with this theme for this run, over the `theme` setting.
    #[arg(long, value_name = "NAME", visible_alias = "use-theme")]
    pub theme: Option<String>,
    /// Run with this profile for this run, over `activeProfile` in settings. A text print run with neither
    /// this nor `FRANK_PROFILE` takes `printProfile`. The `profileEnv`
    /// variable (`FRANK_PROFILE`) is the same switch from the environment; the flag wins. The daemon
    /// session and every lane it spawns use it, and no settings file changes.
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
    /// Read FILE as a settings overlay for this run: its `[bash]`, `[chat]` and `[panel]` keys
    /// replace the resolved values, the same sparse patch `frank config show --overlay` reads.
    #[arg(long = "config", value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// Expand the flags the `[aliases]` table in the agent directory's `settings.toml` lists under
    /// NAME, in place. A single-value flag or switch the command line gives after the `--alias NAME` pair wins over the alias; a repeatable flag adds to the alias's values.
    #[arg(long = "alias", value_name = "NAME")]
    pub alias: Vec<String>,
    /// A message to send. A leading @ reads that file into the message. A bare message runs print mode at a terminal; outside one a prompt takes `-p`, and piped stdin with no positional words is a prompt on its own.
    #[arg(value_name = "MESSAGE")]
    pub messages: Vec<String>,
    /// Inspection subcommand. Without it, `frank` runs print mode or the chat screen.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Subcommands lifted so far. Each exits without starting an agent.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Register extensions.
    Ext {
        #[command(subcommand)]
        cmd: ExtCmd,
    },
    /// Manage local skill plugins.
    Plugin {
        #[command(subcommand)]
        cmd: PluginCmd,
    },
    /// Serve Agent Client Protocol over stdio for editors.
    Acp,
    /// Send a prompt to an external ACP agent over stdio and print its reply.
    AcpClient {
        /// Working directory for the agent session (default: the current directory).
        #[arg(long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Agent command line, split on whitespace; the first word is the program.
        #[arg(long, value_name = "CMDLINE", default_value = "hermes acp")]
        agent_command: String,
        /// The prompt to send to the agent.
        #[arg(value_name = "PROMPT")]
        prompt: String,
    },
    /// Search, query, show and prune saved sessions.
    Sessions {
        #[command(subcommand)]
        cmd: SessionsCmd,
    },
    /// Run a build in a worktree, or wait for an identical one already running.
    Build {
        #[command(subcommand)]
        cmd: BuildCmd,
    },
    /// Turn the factory on or off, or print its state: many agents, landing their work into any project.
    Factory {
        #[command(subcommand)]
        cmd: FactoryCmd,
    },
    /// Report device slots, free disk, and load.
    #[command(subcommand)]
    Gate(GateArgs),
    /// Fetch, build and install the branch the [update] settings name.
    Update(UpdateArgs),
    /// Stop this agent folder's daemon, then remove what Frank installed (binaries, seed, service units, shipped files, daemon state) and keep your own files. --purge also removes ~/.frank.
    Uninstall {
        /// Skip the removal prompt; still never deletes without a terminal for --purge.
        #[arg(long)]
        yes: bool,
        /// Also delete ~/.frank after a second confirmation.
        #[arg(long)]
        purge: bool,
    },
    /// Copy the shipped seats, briefs and base profile from the seed directory into the agent directory, for each unit that is missing. Never overwrites.
    Init {
        /// Refresh the seed directory from DIR first, replacing its seats, briefs and profiles.
        #[arg(long, value_name = "DIR")]
        seed_from: Option<PathBuf>,
        /// With --seed-from, also refresh the seed installed beside this binary, even when init.seedDir names another folder.
        #[arg(long, requires = "seed_from", conflicts_with = "host")]
        installed_seed: bool,
        /// Copy the shipped drive-frank skill into the skills folder of host NAME, as the host table in assets/adapters/hosts.toml names it. With no NAME, list the hosts.
        #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "", conflicts_with = "seed_from")]
        host: Option<String>,
        /// With --host, write into the project's skills folder in the current directory instead of the user's.
        #[arg(long, requires = "host")]
        project: bool,
        /// With --host, print each path that would be written and write nothing.
        #[arg(long, requires = "host")]
        dry_run: bool,
        /// On a Mac, create the work volume NAME (or fix what is missing on it), turn off search indexing and file-event logging there, and put agent worktrees on it.
        #[arg(long, value_name = "NAME", conflicts_with_all = ["seed_from", "host"])]
        volume: Option<String>,
    },
    /// Inspect MCP servers.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Inspect approval tickets: list them, or approve or deny one.
    Approvals {
        #[command(subcommand)]
        cmd: ApprovalsCmd,
    },
    /// Hold the machine awake while lanes run, through the daemon. The verb starts no daemon.
    Awake {
        #[command(subcommand)]
        cmd: AwakeCmd,
    },
    /// Probe a machine over ssh the way build-slot's remote probe does. Read-only; dials no daemon.
    Balance {
        #[command(subcommand)]
        cmd: BalanceCmd,
    },
    /// Commit named paths of the vault repo, or open the agent folder as an Obsidian vault.
    Vault {
        #[command(subcommand)]
        cmd: VaultCmd,
    },
    /// Switch a provider off or on. A provider switched off gets no routes.
    Provider {
        #[command(subcommand)]
        cmd: ProviderCmd,
    },
    /// Pick a chat component and edit its theme colour or fx slot. Writes
    /// `<agent_dir>/themes/<theme>.toml`, which a running chat reloads.
    Studio {
        /// Theme file to write. Defaults to the `theme` setting, or `chat.darkTheme` when that is `auto`.
        #[arg(long, value_name = "NAME")]
        theme: Option<String>,
        /// Row id, for example `footer-activity-build`. Without it, the studio opens on a terminal.
        #[arg(long, value_name = "ID")]
        pick: Option<String>,
        /// 256-colour index written for a colour row.
        #[arg(long, value_name = "N")]
        colour: Option<u8>,
        /// Fx preset written for an fx row.
        #[arg(long, value_name = "NAME")]
        preset: Option<String>,
        /// Fx part written for an fx row.
        #[arg(long, value_name = "NAME")]
        part: Option<String>,
        /// Fx loop written for an fx row.
        #[arg(long, value_name = "BOOL")]
        r#loop: Option<bool>,
    },
    /// Inspect profiles: list them, or show the model each role runs on under one.
    Profile {
        #[command(subcommand)]
        cmd: ProfileCmd,
    },
    /// Check what this install loads: `frank list themes` loads every theme strictly.
    List {
        #[command(subcommand)]
        cmd: ListCmd,
    },
    /// Curate a source tree's agentic environment, or search for an artifact before building it.
    Curation {
        #[command(subcommand)]
        cmd: Option<CurationCmd>,
        /// Source tree to curate.
        #[arg(long, value_name = "DIR", default_value = ".")]
        path: PathBuf,
        /// System profile layer to select.
        #[arg(long, value_name = "NAME")]
        system: Option<String>,
        /// Role profile layer to select.
        #[arg(long, value_name = "NAME")]
        role: Option<String>,
        /// Subrole profile layer to select.
        #[arg(long, value_name = "NAME")]
        subrole: Option<String>,
        /// Entry resolved under the profiles root's `shared/` directory. May be repeated.
        #[arg(long, value_name = "ENTRY")]
        shared: Vec<String>,
    },
    /// Print usage totals over the saved sessions, filtered and grouped by the flags.
    Usage(UsageQuery),
    /// Knowledge base: write a sourced claim as an entry, or search the entries and the docs.
    Kb {
        #[command(subcommand)]
        cmd: KbCmd,
    },
    /// Run one chat slash command on a daemon session: `frank session cmd <id> '/help'`.
    Session {
        #[command(subcommand)]
        cmd: SessionCmd,
    },
    /// One-screen health check: build, daemon, lanes, disk, scratch, credentials.
    Doctor { #[arg(long)] json: bool },
    /// Run the whole side panel in this terminal, fed by the daemon, with no chat. Read-only. q exits.
    Panel,
    /// The state of the work: running units, settled lanes, landings, READY branches, open asks.
    Status {
        /// Print the sections as one JSON object.
        #[arg(long)]
        json: bool,
        /// Print the one-view sections: units with stage, build slots, the pending queue, unread root mail, landings since the installed build, installed vs the trunk (update.remote/update.branch), disk and swap. Text only; reads the daemon, never runs tools/drain.sh.
        #[arg(long, conflicts_with = "json")]
        all: bool,
        /// Print the text with aligned columns, the states coloured on a terminal, and the lanes sparkline. Text only; plain when piped. `FRANK_PRETTY=1` turns it on too.
        #[arg(long, conflicts_with = "json")]
        pretty: bool,
        /// Print one table of the asks: each issue of the GitHub milestone `gate.statusMilestone` and each chat ask typed since the start date, newest first, with its state (done, part landed, running, stuck, not started or no job on record), when it was asked, started and landed, whether the installed build has it, and its cost.
        #[arg(long, conflicts_with_all = ["pretty"])]
        asks: bool,
    },
    /// Measure this build's parts (startup, prompt, model calls, tools, subagents, sessions, TUI,
    /// daemon RPC, build and landing, rivals, perf toggles), three samples each by default. `--help` lists the flags.
    Bench(BenchArgs),
    /// Inspect seats: every loaded seat, then every load problem.
    Seats,
    /// Inspect settings.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Manage the root registry: the project, profile and session each stored root binds. The file
    /// is `daemon.rootsFile` inside the daemon directory, and the daemon opens each stored root at
    /// start. Without a verb it lists the stored roots.
    Roots {
        #[command(subcommand)]
        cmd: Option<RootsCmd>,
    },
    /// Inspect prompts.
    Prompt {
        /// Print the assignment one child of this role would receive, filled for one launch.
        #[arg(long, value_name = "ROLE")]
        brief: Option<String>,
        /// The `goal` slot for `--brief`.
        #[arg(long, value_name = "TEXT", requires = "brief")]
        goal: Option<String>,
        /// A playbook the `--brief` names. Frank fills that playbook's skeleton instead of taking
        /// the whole brief in `--goal`: the goal, the target, the change and the acceptance, plus
        /// the playbook's own steps.
        #[arg(long, value_name = "NAME", requires = "brief")]
        playbook: Option<String>,
        /// The `# Target` section: the files the child may edit. A named `--playbook` fills that playbook's skeleton; with no `--playbook` it stands verbatim under `# Target` in the plain brief, under the seat default's `playbook:` line when one applies.
        #[arg(long, value_name = "TEXT", requires = "brief", allow_hyphen_values = true)]
        target: Option<String>,
        /// The `# Change` section. A named `--playbook` fills that playbook's skeleton; with no `--playbook` it stands verbatim under `# Change` in the plain brief, under the seat default's `playbook:` line when one applies.
        #[arg(long, value_name = "TEXT", requires = "brief", allow_hyphen_values = true)]
        change: Option<String>,
        /// The `# Acceptance` section: one checkable line per check. Its lines are markdown list items, so a value starting with `-` is text, not a flag. A named `--playbook` fills that playbook's skeleton; with no `--playbook` it stands verbatim under `# Acceptance` in the plain brief, under the seat default's `playbook:` line when one applies.
        #[arg(long, value_name = "TEXT", requires = "brief", allow_hyphen_values = true)]
        acceptance: Option<String>,
        /// The `delegable` slot for `--brief`: the scope this launch hands the child.
        #[arg(long, value_name = "SCOPE", requires = "brief")]
        delegable: Option<String>,
        /// Print the prompt blocks a child launched from this role receives, each with its source file.
        #[arg(long, value_name = "ROLE", conflicts_with = "brief")]
        agent: Option<String>,
        #[command(subcommand)]
        cmd: Option<PromptCmd>,
    },
    /// Apply a model set to the role rows, or list the sets.
    Role {
        #[command(subcommand)]
        cmd: crate::role_args::RoleCmd,
    },
    /// List the catalog's models, or show one model's row.
    Model {
        #[command(subcommand)]
        cmd: crate::role_args::ModelCmd,
    },
    /// Manage recurring lane schedules.
    Schedule(crate::schedule_args::ScheduleArgs),
    /// Seal a saved session's page, upload it, and print the link that opens it.
    Share(crate::share_args::ShareArgs),
    /// List the accounts in accounts.toml and the authDir login files: label, provider, credential
    /// source and freshness.
    ///
    /// With no verb it lists. `set` changes or adds an account in accounts.toml, and `rm` removes one.
    Accounts(crate::accounts_args::AccountsArgs),
    /// Sign in to a provider. An `oauth` or `device` provider runs its flow, and the login is stored
    /// under `<agent_dir>/oauth` and added to accounts.toml. An `apiKey` provider takes its key from
    /// stdin or `--key-env`, as `frank provider add` does. A `none` provider needs no sign-in. With no
    /// provider, lists every provider and how it signs in.
    Login {
        /// Provider to sign in to, as `frank provider list` names it.
        provider: Option<String>,
        /// Account label. For an oauth or device login, the row it is stored under; without it the
        /// login chooses. For an apiKey provider, the account of one more key (with
        /// --key-from-stdin); without it the provider's own key is replaced.
        #[arg(long, value_name = "LABEL")]
        label: Option<String>,
        /// Print the sign-in URL without opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// The API root of an apiKey provider. Unset: the catalog's `baseUrl`. Not with --label.
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,
        /// Read an apiKey provider's key from stdin.
        #[arg(long, conflicts_with = "key_env")]
        key_from_stdin: bool,
        /// Read an apiKey provider's key from this environment variable.
        #[arg(long, value_name = "VAR")]
        key_env: Option<String>,
        /// Skip the model-list fetch; add the rows by hand.
        #[arg(long)]
        no_models: bool,
    },
    /// Serve an OpenAI-compatible chat completions API on the loopback address in proxy.listen.
    Proxy(crate::proxy_args::ProxyArgs),
    /// Learn proposed settings and instructions from an old harness session folder. Applies nothing unless `--accept`.
    Intake(crate::intake_args::IntakeArgs),
    /// Start, restart, inspect or stop the one running daemon.
    Daemon(crate::daemon_args::DaemonArgs),
    /// The decision inbox: post an item for the user, list, show, answer, defer, dismiss or open one. Needs a running daemon.
    Inbox(crate::inbox_args::InboxArgs),
    /// Inspect the host: the daemon's status, or the token a network connection must present.
    Host(crate::host_args::HostArgs),
    /// Channel accounts: configured messengers, their dmPolicy and credentials.
    Chan(crate::chan_args::ChanArgs),
    /// Copy the agent directory to an external drive, or verify such a copy.
    Backup {
        /// Target directory on an external drive. The copy lands in `<PATH>/frank-agent-backup`.
        #[arg(long, value_name = "PATH")]
        to: Option<PathBuf>,
        /// Print what would be copied and the free-space check, copying nothing.
        #[arg(long)]
        dry_run: bool,
        /// For tests only: allow a target on the agent directory's device, which is not a backup.
        #[arg(long)]
        allow_same_device: bool,
        #[command(subcommand)]
        cmd: Option<BackupCmd>,
    },
    /// Import an omp, Claude Code, or Codex session file.
    Import(crate::replay_args::ImportArgs),
    /// Inspect, cancel or spawn the daemon's lanes.
    Lane(crate::lane_args::LaneArgs),
    /// Print the daemon's shared task boards, or add, claim or update a task on one.
    Board(crate::lane_args::BoardArgs),
    /// Compare the arms of an experiment over the daemon's lanes.
    Experiment {
        #[command(subcommand)]
        cmd: ExperimentCmd,
    },
    /// List the hub agents with their presence.
    Agents {
        /// Print the rows as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Print the todo items the daemon's panel document carries, one row per item.
    Todos {
        /// Print the rows as one JSON array.
        #[arg(long)]
        json: bool,
        #[command(subcommand)]
        cmd: Option<TodosCmd>,
    },
    /// List the configured rules: name, always-apply, source and description. Not the Rules tab's fired counts.
    Rules {
        /// Print the rows as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Land a finished branch into the project. In a project that sets `factory.checkCommand` it runs the check, then
    /// merges the branch or opens a pull request; elsewhere it lands the gated head into the trunk.
    Land {
        /// The lane, or branch, to land.
        #[arg(value_name = "BRANCH")]
        branch: String,
        /// Trunk branch to land into (default: the repo's trunk).
        #[arg(long, value_name = "BRANCH")]
        trunk: Option<String>,
        /// Remote the trunk is fetched from and pushed to.
        #[arg(long, value_name = "NAME")]
        remote: Option<String>,
        /// Run the checks and print what would land, moving nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Send a message to a hub agent or to a daemon session. A lane's shell speaks as its lane to a
    /// project root and as the root to every other target; a root-addressed send with no project to
    /// name is refused, while other hub names are searched across projects.
    Msg {
        /// The hub agent (a lane id or a task child's label) or the session (id, id prefix or title).
        #[arg(value_name = "AGENT")]
        to: String,
        /// The message.
        #[arg(value_name = "TEXT")]
        text: String,
        /// Print the receipts as one JSON array.
        #[arg(long)]
        json: bool,
        /// Steer a running session at once, even mid tool call. Of the hub agents only the root is steered, and this command refuses any other. A lane sends urgent mail to its own parent with its `hub` tool, and a parent that is working gets it as ordinary mail.
        #[arg(long)]
        urgent: bool,
    },
    /// Read the hub mail queued for a session: the reports the root and its lanes sent it. Drains the
    /// session's mail unless --peek. Needs a running daemon.
    Mail {
        /// The session whose mail to read, as the hub names it.
        #[arg(value_name = "SESSION")]
        session: String,
        /// Leave the mail queued, so the attached chat still gets it.
        #[arg(long)]
        peek: bool,
        /// Keep running and print new mail as it arrives.
        #[arg(long)]
        follow: bool,
        /// Seconds between polls with --follow.
        #[arg(
            long,
            value_name = "SECS",
            default_value_t = 1,
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        interval: u64,
        /// Print one JSON object per envelope per line, instead of one readable line.
        #[arg(long)]
        json: bool,
    },
    /// Plain-file orchestrate bookkeeping. `-h` and `--help` are the verb's own, so they reach it. `orch unit reconcile [--dry-run | --apply]` moves in-flight units whose lane settled or is gone; dry run is the default.
    #[command(disable_help_flag = true)]
    Orch(OrchArgs),
    /// Replay a saved session from a user turn.
    Replay(ReplayArgs),
    /// Run a child in an isolation lane, or print the isolation backend this host would use.
    Task(TaskArgs),
    /// Print time to first token per model: calls, p50 and mean.
    Ttft(TtftArgs),
    /// Classify a message, rate a reply, decide the tool-use check's ask for a message (`tool-use`), list the principles a message should load, or list the decision calls already recorded, with the decision backend (`decision.backend`). Prints one label, or the principle lines, or one line per recorded call.
    #[command(visible_alias = "decisions")]
    Decide {
        #[command(subcommand)]
        cmd: DecideCmd,
    },
    /// Score a report against its brief's acceptance lines with the decision judge.
    Judge {
        /// The brief whose `# Acceptance` bullets are the questions. Required unless `--agreement` is given.
        #[arg(
            long,
            value_name = "FILE",
            required_unless_present = "agreement",
            conflicts_with = "agreement"
        )]
        brief: Option<PathBuf>,
        /// The report the judge reads. Required unless `--agreement` is given.
        #[arg(
            long,
            value_name = "FILE",
            required_unless_present = "agreement",
            conflicts_with = "agreement"
        )]
        report: Option<PathBuf>,
        /// Print the confusion table of the settle judge's flags against what landed on the trunk (`land.targetRef`), and the false-alarm rate. Replaces `--brief` and `--report`.
        #[arg(long)]
        agreement: bool,
        /// The flag ledger `--agreement` reads. Defaults to `<agent_dir>/data/judge-flags.tsv`.
        #[arg(long, value_name = "FILE", requires = "agreement")]
        ledger: Option<PathBuf>,
        /// With `--agreement`: re-score the first N GOOD or BAD lanes that have a transcript with the current judge, and print the before and after false-alarm rates.
        #[arg(long, value_name = "N", requires = "agreement")]
        rescore: Option<usize>,
        /// With `--rescore`: the directory searched for the lanes' transcripts. Defaults to `<agent_dir>/sessions`.
        #[arg(long, value_name = "DIR", requires = "rescore")]
        transcripts: Option<PathBuf>,
    },
}

/// Subcommands of `frank decide`.
#[derive(Debug, Clone, Subcommand)]
pub enum DecideCmd {
    /// Print the label of one message: ask, acknowledgement, question, complaint, decision or other.
    Classify {
        /// The message text.
        text: String,
    },
    /// Print `should <name>` for each principle the message should have loaded.
    Principles {
        /// The message text.
        text: String,
        /// The reply's text naming the principles it loaded, checked against the yes answers.
        #[arg(long, value_name = "TEXT")]
        named: Option<String>,
        /// The text of what the reply read, checked against the yes answers.
        #[arg(long, value_name = "TEXT")]
        reads: Option<String>,
    },
    /// The tool-use check's ask decision for a message: prints `ask` or `none`. `--keyword` uses the word list only. `--table` prints the eval table: one JSON line per row with the word-list and model answers.
    ToolUse {
        /// Use the word list only; no backend call.
        #[arg(long)]
        keyword: bool,
        /// Print the eval table instead of deciding one message.
        #[arg(long)]
        table: bool,
        /// The message text; `-` reads stdin. Required unless `--table` is given.
        text: Option<String>,
    },
    /// Print how a reply answers its message: answers, ignores or partial.
    Rate {
        /// The message the reply answers.
        #[arg(long, value_name = "TEXT")]
        message: String,
        /// The reply to rate.
        #[arg(long, value_name = "TEXT")]
        reply: String,
    },
    /// Print the decision calls already recorded, newest first: `question`, answer, probability, model, latency, cost and the effect the caller named.
    List {
        /// How many rows to print.
        #[arg(long, value_name = "N", default_value_t = 20)]
        last: u32,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProviderCmd {
    /// Switch a provider on: add it to `enabledProviders` and remove it from `disabledProviders`. First puts
    /// back what `provider off` moved, when its record is kept. Then does the same on each `[machines]` host.
    On {
        /// The provider id, as the providers table names it.
        id: String,
        /// Change this machine only. The command passes it to each `[machines]` host it runs on.
        #[arg(long, hide = true)]
        this_machine: bool,
    },
    /// Switch a provider off: remove it from `enabledProviders` and add it to `disabledProviders`, and move every
    /// entry that names it (settings, seats, role files, fallback chains) to a replacement, as `model replace` does.
    /// Running lanes on it move too. Then does the same on each `[machines]` host.
    Off {
        /// The provider id, as the providers table names it.
        id: String,
        /// A model id (`provider/id`) or a provider that takes the place of each entry. Without it, an entry
        /// takes the same model at a switched-on provider with a login, then `defaultModel`.
        #[arg(long, value_name = "PROVIDER_OR_MODEL")]
        to: Option<String>,
        /// Print the table of rows it would change without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Change this machine only. The command passes it to each `[machines]` host it runs on.
        #[arg(long, hide = true)]
        this_machine: bool,
    },
    /// Add a provider's key: the key goes into the keychain, and an account row and a descriptor
    /// are written so its model rows can draw on it.
    Add {
        /// The provider name. A shipped provider's id, or a new name with `--base-url`.
        name: String,
        /// The API root the provider's requests go to. Unset: the shipped `baseUrl`.
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,
        /// Read the key from stdin.
        #[arg(long, conflicts_with = "key_env")]
        key_from_stdin: bool,
        /// Read the key from this environment variable.
        #[arg(long, value_name = "VAR")]
        key_env: Option<String>,
        /// Skip the model-list fetch; add the rows by hand.
        #[arg(long)]
        no_models: bool,
    },
    /// Fetch the model list of a provider already added and write its rows.
    Models {
        /// The provider name, as `frank provider add` took it.
        name: String,
    },
    /// List the shipped providers: how each authenticates, its base URL and its account row.
    List,
    /// Remove a provider's descriptor, its account rows that read a stored key, and those keys in the
    /// keychain. A key that a remaining row or another provider uses stays.
    Rm {
        /// The provider name, as `frank provider add` took it.
        name: String,
    },
}

/// Subcommands of `frank experiment`.
#[derive(Debug, Subcommand)]
pub enum ExperimentCmd {
    /// Print one row per playbook and arm: settled and running lanes, completed share, median cost and median wall time.
    Report {
        /// The experiment to report. Without it, every experiment the daemon holds a lane of.
        #[arg(value_name = "NAME")]
        name: Option<String>,
        /// Print the rows as one JSON array.
        #[arg(long)]
        json: bool,
    },
}

/// Subcommands of `frank awake`.
#[derive(Debug, Subcommand)]
pub enum AwakeCmd {
    /// Hold the machine awake now, even when `daemon.keepAwake` is off.
    On,
    /// Release the hold now, even when `daemon.keepAwake` asks for one.
    Off,
    /// Print whether the daemon holds the machine awake.
    Status,
}

impl AwakeCmd {
    /// The action the daemon runs for this subcommand.
    pub fn action(&self) -> frank_rpc::commands::awake::AwakeAction {
        match self {
            AwakeCmd::On => frank_rpc::commands::awake::AwakeAction::On,
            AwakeCmd::Off => frank_rpc::commands::awake::AwakeAction::Off,
            AwakeCmd::Status => frank_rpc::commands::awake::AwakeAction::Status,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum VaultCmd {
    /// Commit PATH... of the vault repo with MESSAGE. Only the named paths are committed; other changes stay as they are.
    Commit {
        /// The commit message.
        #[arg(short = 'm', long = "message")]
        message: String,
        /// Paths to commit: relative to the current directory, or absolute, inside the vault repo.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Build the agent folder as an Obsidian vault and print its index.
    Open,
}

#[derive(Debug, Subcommand)]
pub enum ProfileCmd {
    /// List every profile: a `*` on the active one, its source directory and its role-row count.
    List,
    /// Print the model that wins for each role under a profile, and where each row comes from.
    Show {
        /// The profile's folder name. Defaults to the active profile.
        name: Option<String>,
    },
    /// Creates `profiles/NAME/profile.toml` extending another profile (default `default`).
    New {
        /// The new profile's folder name.
        name: String,
        /// The profile to extend. Defaults to `default`.
        #[arg(long)]
        from: Option<String>,
    },
    /// Sets one key in a profile's `profile.toml`: a dotted settings key, `models.ROLE` or
    /// `playbooks.NAME`. The value is TOML (`true`, `3`, `["a", "b"]`), else a plain string.
    Set {
        /// The profile's folder name.
        name: String,
        /// The key, for example `compaction.summary`, `models.root` or `playbooks.review`.
        key: String,
        /// The value to write.
        value: String,
    },
    /// Removes one key from a profile's `profile.toml`.
    Unset {
        /// The profile's folder name.
        name: String,
        /// The key to remove, written as for `set`.
        key: String,
    },
}

/// The `frank todos` subcommands.
#[derive(Debug, Subcommand)]
pub enum TodosCmd {
    /// Remove items from the shared root todo list, after a backup. With no flag it removes all.
    Clear {
        /// Only the items of this phase.
        #[arg(long, value_name = "NAME")]
        phase: Option<String>,
        /// Only items added more than this many days ago, as 30d.
        #[arg(long, value_name = "Nd", value_parser = older_than_days)]
        older_than: Option<u64>,
    },
}

/// `frank roots`: the root registry under the agent directory.
#[derive(Debug, Subcommand)]
pub enum RootsCmd {
    /// List every stored root in the daemon directory's `daemon.rootsFile`, one tab-separated line:
    /// label, cwd, profile, session id. Prints nothing when the file is missing.
    List,
    /// Add a root to the daemon directory's `daemon.rootsFile`. The daemon opens it with its cwd and
    /// profile at its next start.
    Add {
        /// Unique label shown in the chooser.
        label: String,
        /// Project directory the root runs in.
        #[arg(long, value_name = "DIR")]
        cwd: PathBuf,
        /// Profile the root opens with.
        #[arg(long, value_name = "PROFILE")]
        profile: String,
        /// Journal identity. Defaults to the label.
        #[arg(long, value_name = "ID")]
        session_id: Option<String>,
    },
    /// Remove a root. Its session journal stays on disk.
    Remove {
        /// Label of the root to remove.
        label: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum PromptCmd {
    /// Print every prompt block with its source and byte size.
    Dump,
    /// Run the named profile as a candidate prompt and set activeProfile only after its canary passes.
    Promote {
        /// Profile name to promote.
        name: String,
    },
}

/// Subcommands of `frank config`.
#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Print every settings key with its value and origin.
    Show {
        /// Apply a sparse overlay file to the shown values. The three groups it may patch are `[bash]`, `[chat]` and `[panel]`.
        #[arg(long, value_name = "FILE")]
        overlay: Option<PathBuf>,
        /// Print one JSON document (`{"schema_version":1,"settings":[…]}`) instead of the plain listing.
        #[arg(long)]
        json: bool,
        /// Show only the row with this id: a settings key, or a row below one such as `modelRoles.reviewer`. Fails when no row has it.
        #[arg(long, value_name = "KEY")]
        key: Option<String>,
        /// With `--key`, also print the file and line that set the value, the recorded reason, and who last changed it and when.
        #[arg(long, requires = "key")]
        why: bool,
    },
    /// Print the settings schema, with when a change to each key takes effect: one JSON document with `--json`, else the plain listing.
    Schema {
        /// Print only the key with this id and the keys under it: `lanes` prints every `lanes.…` key. Fails when none matches, naming the closest key.
        prefix: Option<String>,
        /// Print one JSON document instead of the plain listing.
        #[arg(long)]
        json: bool,
    },
    /// Check the settings files, every profile and `models.toml`, print each problem with its file, and exit 1 when there is one. It only reads files.
    Check,
    /// Write one or more `key=value` pairs in one call: any settings registry key, a `modelRoles` row (a model id, optionally `id@level`, whose level goes to the role's `thinkingLevelsByRole` row), a `task.presets` table, a `modelSets` table, a `[[models]]` catalog row, `task.panels.<seat>`, `seat.<name>.thinking`, or `seat.<name>.chain`. Every value is type-checked before anything is written, and the file is copied to `<name>.bak-<unix seconds>` once. The older `key value` pair form still works for one write. `--file <NAME>` writes to `settings.toml` or `<name>.toml` in `settings.d/` (relative names only). `--why <TEXT>` records the reason. `--machine <NAME>` sets the pairs on that `[machines]` peer.
    Set(crate::commands::config::ConfigSetArgs),
    /// Print the recent settings changes, newest first: when, the key, its old and new value, who made it, and why when a reason was given.
    Changes {
        /// How many changes to print. Default 20.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Show only the changes to this key.
        #[arg(long, value_name = "KEY")]
        key: Option<String>,
        /// Print one JSON array of every field of each change instead of the plain listing.
        #[arg(long)]
        json: bool,
    },
    /// Add, edit, price, remove or show a `[[models]]` row of `models.toml`.
    Models {
        #[command(subcommand)]
        cmd: ModelsCmd,
    },
}

/// The `frank backup` subcommands. Without one, `frank backup --to PATH` copies.
#[derive(Debug, Subcommand)]
pub enum BackupCmd {
    /// Check the copy at `--to` against the agent directory: every file present, sizes equal, sqlite files intact.
    Verify {
        /// Target directory that holds `frank-agent-backup`.
        #[arg(long, value_name = "PATH")]
        to: PathBuf,
        /// Read only the copies that are new or whose size, time or mode changed; take the others on trust.
        #[arg(long)]
        quick: bool,
    },
}

/// Subcommands of `frank list`.
#[derive(Debug, Subcommand)]
pub enum ListCmd {
    /// Load every theme strictly: the built-ins and each file in the agent directory's themes/. Prints `<name> ok` per good theme; a bad one prints its error to stderr, the rest still list, and the exit is 1.
    Themes,
}

#[derive(Debug, Subcommand)]
pub enum ApprovalsCmd {
    /// List approval tickets: id, status, tool name and args, in id order.
    List {
        /// Print one JSON array instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Approve a ticket with `--approve`, or deny it without.
    Resolve {
        /// The ticket id `frank approvals list` prints.
        id: String,
        /// Approve the ticket. Without it the ticket is denied.
        #[arg(long)]
        approve: bool,
    },
}

/// Subcommands of `frank curation`. Without one, the command prints the curated tree.
#[derive(Debug, Subcommand)]
pub enum CurationCmd {
    /// Search for an artifact across the repo, the ledgers, the harness, the tools and the foreign trees, and print the verdict.
    Find(CurationFindArgs),
}

/// Flags of `frank curation find`. `NAME` is the artifact to look for.
#[derive(Debug, clap::Args)]
pub struct CurationFindArgs {
    /// Name of the artifact to look for.
    pub name: String,
    /// Tree to search first.
    #[arg(long, value_name = "DIR", default_value = ".")]
    pub path: PathBuf,
    /// What the artifact is for, printed with the verdict.
    #[arg(
        long,
        value_name = "TEXT",
        default_value = "find or build the named artifact"
    )]
    pub intent: String,
    /// Kind of artifact, which decides the searches the scan runs.
    #[arg(long, value_enum, value_name = "CLASS")]
    pub class: Option<CurationClass>,
    /// Take the reinvention deliberately, whatever the search found.
    #[arg(long)]
    pub reinvent: bool,
    /// Print one JSON object instead of text.
    #[arg(long)]
    pub json: bool,
}

/// The artifact classes `frank curation find` searches for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CurationClass {
    /// Code that already exists and can be reused.
    CodeReuse,
    /// A pattern or convention to follow.
    Pattern,
    /// Data or a ledger entry.
    Data,
    /// An instruction document or a skill.
    Instruction,
    /// Prior research.
    Research,
    /// Harness, tool or foreign-tree artifact.
    Harness,
}

impl CurationClass {
    /// The class name `curation::find::ArtifactClass::from_name` takes.
    pub fn name(self) -> &'static str {
        match self {
            CurationClass::CodeReuse => "code-reuse",
            CurationClass::Pattern => "pattern",
            CurationClass::Data => "data",
            CurationClass::Instruction => "instruction",
            CurationClass::Research => "research",
            CurationClass::Harness => "harness",
        }
    }
}

/// The `frank kb` subcommands.
#[derive(Debug, Subcommand)]
pub enum KbCmd {
    /// Write one knowledge base entry: a claim, its confidence and the sources it rests on. Prints the written path.
    Add(Box<KbAddArgs>),
    /// Search the knowledge base entries and the docs for words, and print each match with its staleness.
    Search {
        /// Words to find; joined with spaces.
        #[arg(required = true)]
        words: Vec<String>,
        /// Most matches to print.
        #[arg(long, value_name = "N", default_value_t = 10)]
        limit: usize,
    },
    /// Print the research map's entries that contain every word; when none does, the entries with the best match on the rarest words. Each hit is one entry whose first line ends with its topic; hits naming the most words in their tags or report name come first. Reads kb.map; builds no index.
    Map {
        /// Words to find. Each word is matched on its own, not as one phrase; a block containing every word is printed first, otherwise the blocks with the best match on the rarest words are printed.
        #[arg(required = true)]
        words: Vec<String>,
    },
}

/// Flags of `frank kb add`.
#[derive(Debug, clap::Args)]
pub struct KbAddArgs {
    /// What the entry is about.
    #[arg(long, value_name = "TOPIC")]
    pub topic: Option<String>,
    /// The claim the entry makes.
    #[arg(long, value_name = "CLAIM")]
    pub claim: Option<String>,
    /// A source the claim rests on: a url, a file:line at a commit, or a command and its output. Repeatable; required.
    #[arg(long, value_name = "LOCATOR")]
    pub source: Vec<String>,
    /// Version of the first source, which `--source-probe` must reproduce.
    #[arg(long, value_name = "VERSION")]
    pub source_version: Option<String>,
    /// Shell command, run in the project root, whose trimmed output is the first source's version.
    #[arg(long, value_name = "CMD")]
    pub source_probe: Option<String>,
    /// How sure the entry is: verified, read, inferred or unverified. Defaults to unverified.
    #[arg(long, value_name = "LEVEL")]
    pub confidence: Option<String>,
    /// Date (YYYY-MM-DD) after which the entry is stale.
    #[arg(long, value_name = "DATE")]
    pub recheck_by: Option<String>,
    /// Id of an entry this one replaces. Repeatable.
    #[arg(long, value_name = "ID")]
    pub supersedes: Vec<String>,
    /// Tag for the entry. Repeatable.
    #[arg(long, value_name = "TAG")]
    pub tag: Vec<String>,
    /// Who wrote the entry. Defaults to empty.
    #[arg(long, value_name = "AUTHOR")]
    pub author: Option<String>,
    /// The evidence the claim rests on, as the entry body.
    #[arg(long, value_name = "TEXT")]
    pub evidence: Option<String>,
}

/// Flags of `frank usage`. With none set it prints the totals of every saved call.
#[derive(Debug, clap::Args)]
pub struct UsageQuery {
    /// Check the index with PRAGMA quick_check and refuse when it passes; otherwise move the damaged file aside and rebuild it from every session file under the whole sessions root. Refuses with --session-dir.
    #[arg(long)]
    pub rebuild: bool,
    /// Delete derived index rows older than `metrics.retentionDays` (call, tool_call, rollup, event, prompt_block, pending_call and account quota snapshot rows, and transcript search hit rows older than the cutoff by `ts_ms`), then vacuum when free pages meet `metrics.vacuumFreePercent`, before the query runs. `0` deletes nothing.
    #[arg(long)]
    pub prune: bool,
    /// Copy cli-proxy usage_events into the metrics index and print one line per row.
    #[arg(long, value_name = "NAME")]
    pub source: Option<String>,
    /// Answer from the `call` rows instead of the rollup.
    #[arg(long)]
    pub from_calls: bool,
    /// Print one JSON object instead of text.
    #[arg(long)]
    pub json: bool,
    /// Count calls from this time on: `today`, `<n>d`, `<n>h` or a date like `2026-10-01`.
    #[arg(long, value_name = "WHEN", value_parser = parse_when)]
    pub since: Option<TimeBound>,
    /// Count calls before this time, exclusive. A bare date covers that whole UTC day. Same forms as `--since`.
    #[arg(long, value_name = "WHEN", value_parser = parse_when)]
    pub until: Option<TimeBound>,
    /// Only calls in the session with this id.
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
    /// Only calls whose served model, or requested model when none was served, is this id.
    #[arg(long, value_name = "ID")]
    pub model: Option<String>,
    /// Only calls through this provider.
    #[arg(long, value_name = "P")]
    pub provider: Option<String>,
    /// Only calls on this account label.
    #[arg(long, value_name = "LABEL")]
    pub account: Option<String>,
    /// Only calls on this lane.
    #[arg(long, value_name = "LANE")]
    pub lane: Option<String>,
    /// Only calls with this outcome.
    #[arg(long, value_enum, value_name = "OUTCOME")]
    pub outcome: Option<UsageOutcome>,
    /// Only calls with this purpose.
    #[arg(long, value_enum, value_name = "PURPOSE")]
    pub purpose: Option<UsagePurpose>,
    /// Only sessions that called this tool.
    #[arg(long, value_name = "NAME")]
    pub tool: Option<String>,
    /// Print one row per value of this key. Fingerprint rows follow the first call that used each prompt. Other keys are ordered by the key. `cause` prints the prompt-cache misses by cause instead of the call rows. Comma-separate keys to group by several; with `--landings`, `hour` and `kind` group the landing record. `role`, `seat`, `playbook` and `profile` alone, or together, print the `--lanes` view.
    #[arg(
        long,
        visible_alias = "by",
        value_enum,
        value_delimiter = ',',
        value_name = "KEY"
    )]
    pub group_by: Vec<UsageGroupBy>,
    /// Print one row per unit the `program.store` TSV names: its stack, state, verdict and build.
    #[arg(long)]
    pub units: bool,
    /// Print one row per build hold the archive's `build` table holds (from `builds.tsv`).
    #[arg(long)]
    pub builds: bool,
    /// Print one row per `land/*` tag: the commit it carries, its date and the units it landed.
    #[arg(long)]
    pub landings: bool,
    /// Print one statistics row per group of lane runs: runs, landed, and mean, median, p90 and total of tokens, cost and wall time. Group with --group-by lane, role, seat, playbook, model, profile or a mix.
    #[arg(long, conflicts_with = "issues")]
    pub lanes: bool,
    /// Print one row per GitHub issue the lane runs worked on: runs, tokens, cost, landed, failed and the first and last run time.
    #[arg(long, conflicts_with_all = ["units", "builds", "landings", "lanes", "sessions", "group_by"])]
    pub issues: bool,
    /// Print one row per chat session with lanes: the CPU and memory of its lanes' processes, cargo and rustc counted apart. Reads the running daemon, not the index.
    #[arg(long, conflicts_with_all = ["units", "builds", "landings", "lanes", "issues", "group_by"])]
    pub sessions: bool,
    /// Manage the subscription plans `frank usage` prices a window with.
    #[command(subcommand)]
    pub plan: Option<UsageCmd>,
}

/// The `frank usage` subcommands.
#[derive(Debug, Subcommand)]
pub enum UsageCmd {
    /// Store a subscription plan, or list the stored ones.
    Plan {
        #[command(subcommand)]
        cmd: PlanCmd,
    },
}

/// Subcommands of `frank usage plan`. Both act on `<agent_dir>/plans.toml` and print one row per
/// plan: its label, its fee in USD, and the days it covers.
#[derive(Debug, Subcommand)]
pub enum PlanCmd {
    /// Store a plan and print its row.
    Add(Box<PlanAdd>),
    /// Print one row per stored plan.
    List,
}

/// Flags of `frank usage plan add`.
#[derive(Debug, clap::Args)]
pub struct PlanAdd {
    /// Label of the plan. It must be unique.
    #[arg(long, value_name = "NAME")]
    pub label: String,
    /// Monthly fee in USD, such as 30 or 19.99.
    #[arg(long, value_name = "USD")]
    pub fee: String,
    /// First day the plan applies, `YYYY-MM-DD`, inclusive.
    #[arg(long, value_name = "DATE")]
    pub starts: String,
    /// Last day the plan applies, `YYYY-MM-DD`, inclusive. Without it the plan never ends.
    #[arg(long, value_name = "DATE")]
    pub ends: Option<String>,
    /// Model the plan covers. Without it the plan covers every model.
    #[arg(long, value_name = "ID")]
    pub model: Option<String>,
}

impl UsageCmd {
    /// The plan command the modes layer runs.
    pub fn change(&self) -> frank_diagnostics::usage::plans::Change {
        match self {
            UsageCmd::Plan { cmd } => cmd.change(),
        }
    }
}

/// The clap name of a value enum variant, which is the wire name the modes layer matches.
fn wire_name<T: ValueEnum>(value: &T) -> String {
    value
        .to_possible_value()
        .expect("every usage value enum variant has a name")
        .get_name()
        .to_owned()
}

impl UsageQuery {
    pub fn request(&self) -> frank_diagnostics::usage::Request {
        frank_diagnostics::usage::Request {
            rebuild: self.rebuild,
            prune: self.prune,
            source: self.source.clone(),
            from_calls: self.from_calls,
            json: self.json,
            since: self.since,
            until: self.until,
            session: self.session.clone(),
            model: self.model.clone(),
            provider: self.provider.clone(),
            account: self.account.clone(),
            lane: self.lane.clone(),
            outcome: self.outcome.as_ref().map(wire_name),
            purpose: self.purpose.as_ref().map(wire_name),
            tool: self.tool.clone(),
            group_by: (!self.group_by.is_empty()).then(|| {
                self.group_by
                    .iter()
                    .map(wire_name)
                    .collect::<Vec<_>>()
                    .join(",")
            }),
            units: self.units,
            builds: self.builds,
            landings: self.landings,
            lanes: self.lanes,
            issues: self.issues,
        }
    }
}

impl PlanCmd {
    /// The plan command the modes layer runs.
    pub fn change(&self) -> frank_diagnostics::usage::plans::Change {
        match self {
            PlanCmd::Add(add) => frank_diagnostics::usage::plans::Change::Add {
                label: add.label.clone(),
                fee: add.fee.clone(),
                starts: add.starts.clone(),
                ends: add.ends.clone(),
                model: add.model.clone(),
            },
            PlanCmd::List => frank_diagnostics::usage::plans::Change::List,
        }
    }
}

/// Call outcome, as the journal records it.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum UsageOutcome {
    /// The call finished.
    Ok,
    /// The call failed.
    Error,
    /// The call was cut off before it finished.
    Aborted,
}

/// Call purpose, as the journal records it.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum UsagePurpose {
    /// A user turn.
    Turn,
    /// A context compaction.
    Compaction,
    /// A memory extraction call, at a session end or after a compaction.
    Memory,
}

/// Usage grouping key.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum UsageGroupBy {
    /// UTC calendar day of the call.
    Day,
    /// Served model, or requested model when none was served.
    Model,
    /// Provider.
    Provider,
    /// Account label.
    Account,
    /// Lane. With --lanes, one row per lane run.
    Lane,
    /// Seat the lane ran as. Alone, or with `seat`, `playbook` and `profile`, it selects the `--lanes` view.
    Role,
    /// Session id.
    Session,
    /// Outcome.
    Outcome,
    /// Tool name the session called.
    Tool,
    /// Purpose.
    Purpose,
    /// Prompt fingerprint.
    Fingerprint,
    /// Cause of each prompt-cache miss over Anthropic calls, with the extra cost of the misses.
    Cause,
    /// Hour the landing started, `YYYY-MM-DDTHH`, from the landing record (`--landings`).
    Hour,
    /// Landing kind, the record's fifth column (`--landings`).
    Kind,
    /// The seat that ran a lane run; with --lanes only.
    Seat,
    /// The playbook a lane run followed; with --lanes only.
    Playbook,
    /// The named setup a lane run used; with --lanes only. A run with none recorded has no name, nor does a run on the default setup unless an earlier build archived it as `default`.
    Profile,
    /// What started the lane: a person, a schedule or the pool. A call no lane made groups as chat, and one with no recorded trigger as unknown.
    Trigger,
    /// The unit recorded for the lane whose session made the call. A call with none prints as `?`.
    Task,
}

/// The `frank sessions` subcommands.
#[derive(Debug, Subcommand)]
pub enum SessionsCmd {
    /// Ingest every saved session transcript and the usage rows into the archive database; a rerun adds only what is new.
    Archive {
        /// Sessions root to archive. Defaults to the root `frank usage` reads.
        #[arg(long, value_name = "DIR")]
        session_dir: Option<std::path::PathBuf>,
        /// Extra session root to archive for this run, as NAME=PATH; repeatable. A name already in sessionSearch.roots is replaced for this run.
        #[arg(long, value_name = "NAME=PATH")]
        root: Vec<String>,
        /// Roles whose transcript text this run archives, comma-separated; overrides sessionSearch.archiveRoles for this run.
        #[arg(long, value_name = "ROLES")]
        roles: Option<String>,
        /// Print one JSON object instead of text.
        #[arg(long)]
        json: bool,
        /// Longest wait, in seconds, for another archive run's lock; the pass also stops at sessionSearch.archiveSecs, whichever is shorter.
        #[arg(long, value_name = "SECS")]
        lock_wait_secs: Option<u64>,
        /// Ingest this reviewer's lane verdict before the pass, even when no lane_runs row exists yet. Repeatable.
        #[arg(long, value_name = "LANE")]
        lane: Vec<String>,
    },
    /// Search the archive database for text; reads no session file unless --transcripts is given.
    Search {
        /// Text to find in the archived messages, or with --transcripts in the session files.
        query: String,
        /// Most matches to print.
        #[arg(long, value_name = "N", default_value_t = 20)]
        limit: usize,
        /// Only messages archived from this source root (a root name the archive stores).
        #[arg(long, value_name = "NAME")]
        source: Option<String>,
        /// Only messages of root chats and lanes that carry this tag (`frank sessions tags` lists them); no documents. Repeatable: a session must carry every one.
        #[arg(long, value_name = "TAG")]
        tag: Vec<String>,
        /// Also search the registered cold files, after the hot rows.
        #[arg(long)]
        cold: bool,
        /// Search the session transcript files through their index instead of the archive, for a case-insensitive substring. Not with --tag, --source or --cold.
        #[arg(long)]
        transcripts: bool,
        /// Continue after the `next:` token an earlier page printed; with --transcripts only.
        #[arg(long, value_name = "TOKEN", requires = "transcripts")]
        cursor: Option<String>,
        /// Sessions root to search; with --transcripts only. Defaults to the root `frank usage` reads.
        #[arg(long, value_name = "DIR", requires = "transcripts")]
        session_dir: Option<std::path::PathBuf>,
        /// Drop the transcript index and rebuild it from every session file; with --transcripts only.
        #[arg(long, requires = "transcripts")]
        rebuild: bool,
        /// Print one JSON object instead of text.
        #[arg(long)]
        json: bool,
    },
    /// List the tags in the archive with how many documents, bake-off rows, lanes or root chats carry each, most used first; reads only.
    Tags {
        /// List what carries this tag, and why, instead of the counts.
        #[arg(long, value_name = "TAG")]
        tag: Option<String>,
        /// Most rows to print; 0 prints all. A cut list says how many were left out.
        #[arg(long, value_name = "N", default_value_t = 20)]
        limit: usize,
        /// Print one JSON object instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Run a read-only SQL query over the sessions archive database, or with `--metrics` over the metrics index.
    Query {
        /// Refuse any statement that writes (the connection is always opened read-only).
        #[arg(long, required = true)]
        readonly: bool,
        /// Run the statement against `metrics.sqlite` (`metrics.dbPath`) instead of the sessions archive.
        #[arg(long)]
        metrics: bool,
        /// SQL statement, exactly one, read-only.
        sql: String,
        /// Print rows as one JSON array of objects.
        #[arg(long)]
        json: bool,
    },
    /// Print a saved session one step at a time: one block per step, read in place and never written.
    Show {
        /// Session id or id prefix, or the path of a `.jsonl` session file.
        id: String,
        /// Print one block per step. Required: `show` has no other view.
        #[arg(long, required = true)]
        steps: bool,
        /// Print each message whole: whitespace still collapsed, never cut. Without it a message past 160 characters is cut with `…`.
        #[arg(long)]
        full: bool,
    },
    /// Remove the descriptors of unloaded sessions not used within daemon.sessionRetentionDays days; the session files stay. Asks the running daemon and prints `removed N`.
    Prune,
    /// Replace the stored text of archived message rows by id with a removal marker; the session files are rewritten to match. Repeatable `--id`.
    Redact {
        #[arg(long = "id", value_name = "ID", required = true)]
        ids: Vec<i64>,
    },
    /// Register, list and seal cold session database files
    Cold {
        #[command(subcommand)]
        cmd: ColdCmd,
    },
    /// Copy the compressed transcripts of settled lanes to sessions.offload.folder on the sessions.offload.host machine and check their sha256 there. Without --remove-local nothing local is deleted.
    Offload {
        /// Only transcripts not changed for this many days, as 30d.
        #[arg(long, value_name = "Nd", value_parser = older_than_days)]
        older_than: Option<u64>,
        /// Print what would be copied and removed; touch neither the network nor any file.
        #[arg(long)]
        dry_run: bool,
        /// After every copy is checked, delete checked local files, oldest first, until the tree fits sessions.maxBytesGb (0: every checked file).
        #[arg(long)]
        remove_local: bool,
    },
    /// Put a backup copy of the session database back in place. Refuses while a daemon or another process uses the database; the present database is moved aside under a dated name, never deleted.
    Restore {
        /// Copy to restore: a `.bak.zst` file or a plain SQLite file. Defaults to the daemon's rolling copy; with several copies there, name one.
        #[arg(long, value_name = "FILE")]
        from: Option<PathBuf>,
        /// Unpack and check the copy and print the same counts, then remove the unpacked file and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Copy one offloaded transcript back from the machine that holds it and check its sha256.
    Fetch {
        /// Session id, id prefix, or transcript path.
        session: String,
    },
    /// Print where the transcript of each path is now, one tab-separated line per path: plain, packed, moved or gone, then the path, then the host that holds a moved one. Reads only.
    Locate {
        /// Transcript path, as `lane_runs.transcript` stores it.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
    /// Label every finished job in an archive copy with the labels a job gets as it ends, for every month held; a rerun rewrites the same rows.
    FillLabels {
        /// Writable SQLite archive copy to fill, with `lane_runs` and `lane_results`. Copy the live store first.
        file: PathBuf,
        /// `labels.sqlite`: after the labels are written, copies the fields its usable hand checks name into the rows still NULL.
        #[arg(long, value_name = "PATH")]
        labels: Option<PathBuf>,
    },
    /// Copy the older lane runs and reviews of a history file into the archive's history tables; a rerun adds only what is new.
    ImportHistory {
        /// SQLite file with `lane_runs` and `review_runs` tables; opened read-only.
        file: PathBuf,
    },
}

/// The `frank sessions cold` subcommands.
#[derive(Debug, Subcommand)]
pub enum ColdCmd {
    /// Register a cold database file in the hot cold_segment catalog (opens it read-only)
    Add {
        /// Cold database file to register, absolute or relative to the current directory
        file: PathBuf,
        /// Print one JSON object
        #[arg(long)]
        json: bool,
    },
    /// List cold segments from the hot catalog
    List {
        /// Print a JSON array
        #[arg(long)]
        json: bool,
    },
    /// Move old child sessions' message rows out of the live archive into checked cold files
    Seal {
        /// Seal sessions whose newest message is before this UTC day: a date like 2026-12-01, or 14d
        #[arg(long, value_name = "WHEN", value_parser = parse_when)]
        before: TimeBound,
        /// Session or lane id to leave in the live archive; repeat for more
        #[arg(long = "keep-session", value_name = "ID")]
        keep_sessions: Vec<String>,
        /// Print rows, bytes and sessions per day and write nothing
        #[arg(long)]
        dry_run: bool,
    },
}

/// Output mode, chosen by `--mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// Print the reply as text, or open the chat screen.
    Text,
    /// Print the session header, then every agent event, as JSON lines. Takes a message, `-p` or stdin.
    Json,
    /// Read JSONL commands on stdin and answer each on stdout, on the session `frank daemon rpc` opens. Excludes `--print`.
    Rpc,
    /// Serve Agent Client Protocol over stdio, as `frank acp` does.
    Acp,
}

impl Args {
    /// True when the command is `daemon ps` or `daemon attach`, the two verbs `--endpoint` reaches.
    fn endpoint_verb(&self) -> bool {
        matches!(
            &self.command,
            Some(Command::Daemon(daemon))
                if matches!(daemon.cmd, crate::daemon_args::DaemonCmd::Ps { .. } | crate::daemon_args::DaemonCmd::Attach { .. })
        )
    }

    /// Parses the process arguments, expands aliases and refuses flag combinations that do not work together.
    pub fn parse_args() -> Result<Self, String> {
        let argv = expand_short_aliases(std::env::args_os().collect());
        let argv = expand_aliases(argv)?;
        let args = Self::parse_from(argv);
        if args.endpoint.is_some() && !args.endpoint_verb() {
            return Err("`--endpoint` is read by `frank daemon ps` and `frank daemon attach` only in this build".to_owned());
        }
        if args.export.is_some() && args.mode != Mode::Text {
            return Err("`--mode json` cannot be used with `--export`".to_owned());
        }
        if args.command.is_none()
            && args.print.is_none()
            && let Some(word) = args.messages.first()
            && let Some(name) = mistyped_subcommand(word, &subcommand_names())
        {
            return Err(no_such_command(word, name));
        }
        if args.command.is_none()
            && args.print.is_none()
            && let Some(word) = args.messages.first()
            && let Some((_, name)) = COMMAND_NOUNS.iter().find(|(noun, _)| *noun == word.as_str())
        {
            return Err(no_such_command(word, name));
        }
        if let Some(Command::Sessions {
            cmd: SessionsCmd::Search { transcripts: true, source, tag, cold, .. },
        }) = &args.command
            && (source.is_some() || !tag.is_empty() || *cold)
        {
            return Err("`--tag`, `--source` and `--cold` need the archive mode and cannot be used with `--transcripts`".to_owned());
        }
        if args.mode == Mode::Rpc && args.print.is_some() {
            return Err("`--mode rpc` cannot be used with `--print`".to_owned());
        }
        if let Some((start, flag)) = args.refused_limit() {
            return Err(format!("`{start}` cannot honour `{flag}`: the daemon builds the session's tools from its settings"));
        }
        if args.resume && args.export.is_some() {
            return Err("`--resume` is for the chat screen and cannot be used with `--export`".to_owned());
        }
        if args.resume && args.mode != Mode::Text {
            return Err("`--resume` is for the chat screen and cannot be used with `--mode json`".to_owned());
        }
        if args.resume && !args.messages.is_empty() {
            return Err("`--resume` is for the chat screen and cannot be used with a message".to_owned());
        }
        if args.command.is_some()
            && let Some((_, flag)) = args.chat_flags().iter().find(|(set, _)| *set)
        {
            return Err(format!("`{flag}` cannot be used with a subcommand"));
        }
        if args.panel && (args.command.is_some() || args.export.is_some() || !args.messages.is_empty() || args.goal.is_some()) {
            return Err("`--panel` is for the chat screen and cannot be used with a subcommand, `--export`, a message or `--goal`".to_owned());
        }
        if args.panel && args.mode != Mode::Text {
            return Err("`--panel` is for the chat screen and cannot be used with `--mode json|rpc`".to_owned());
        }
        if args.tab.is_some() && (args.export.is_some() || args.print.is_some() || args.panel || args.mode != Mode::Text || args.resume || !args.messages.is_empty() || args.goal.is_some()) {
            return Err("`--tab` runs one sidebar tab and cannot be used with `--export`, `--print`, `--panel`, `--mode json|rpc|acp`, `--resume`, a message or `--goal`".to_owned());
        }
        Ok(args)
    }

    /// The flags of a chat or print run that a subcommand refuses, each with whether it was given.
    fn chat_flags(&self) -> [(bool, &'static str); 13] {
        [
            (self.continue_session, "--continue"),
            (self.resume, "--resume"),
            (self.session.is_some(), "--session"),
            (self.session_id.is_some(), "--session-id"),
            (self.fork.is_some(), "--fork"),
            (self.name.is_some(), "--name"),
            (self.session_dir.is_some(), "--session-dir"),
            (self.no_session, "--no-session"),
            (self.export.is_some(), "--export"),
            (self.goal.is_some(), "--goal"),
            (self.panel, "--panel"),
            (self.tab.is_some(), "--tab"),
            (self.mode != Mode::Text, "--mode"),
        ]
    }

    /// The first given flag that limits the agent and that this start cannot carry to the session the
    /// daemon builds, after the start's name. `--approval-mode` reaches that session on every such
    /// start but `frank daemon rpc`; `yolo` and `--allow all` limit nothing.
    fn refused_limit(&self) -> Option<(&'static str, &'static str)> {
        let start = match &self.command {
            None if self.mode == Mode::Rpc => "--mode rpc",
            None if self.mode == Mode::Acp => "--mode acp",
            Some(Command::Acp) => "frank acp",
            Some(Command::Daemon(daemon)) if matches!(daemon.cmd, crate::daemon_args::DaemonCmd::Rpc { .. }) => "frank daemon rpc",
            _ => return None,
        };
        let held = start == "frank daemon rpc" && self.approval_mode.as_deref().is_some_and(|mode| mode != "yolo");
        [
            (self.read_only, "--read-only"),
            (self.no_tools, "--no-tools"),
            (self.allow.as_ref().is_some_and(|allow| *allow != ToolAllow::All), "--allow"),
            (!self.tools.is_empty(), "--tools"),
            (!self.exclude_tools.is_empty(), "--exclude-tools"),
            (!self.read_roots.is_empty(), "--read-root"),
            (self.no_builtin_tools, "--no-builtin-tools"),
            (self.plan, "--plan"),
            (held, "--approval-mode"),
        ]
        .into_iter()
        .find(|(set, _)| *set)
        .map(|(_, flag)| (start, flag))
    }

    /// The given flags an `--mode rpc` start does not read, for its stderr line. `--approval-mode`,
    /// `--profile`, the trust flags and `--fork`, with its `--session-dir`, do reach the session.
    pub fn rpc_ignored_flags(&self) -> Vec<&'static str> {
        let chat = self
            .chat_flags()
            .into_iter()
            .filter(|(_, flag)| !matches!(*flag, "--mode" | "--fork" | "--session-dir"));
        let run = [
            (self.session_dir.is_some() && self.fork.is_none(), "--session-dir"),
            (self.model.is_some(), "--model"),
            (self.provider.is_some(), "--provider"),
            (!self.models.is_empty(), "--models"),
            (self.thinking.is_some(), "--thinking"),
            (self.account.is_some(), "--account"),
            (self.api_key.is_some(), "--api-key"),
            (self.allow.is_some(), "--allow"),
            (self.system_prompt.is_some(), "--system-prompt"),
            (!self.append_system_prompt.is_empty(), "--append-system-prompt"),
            (self.no_mcp, "--no-mcp"),
            (self.no_context_files, "--no-context-files"),
            (self.no_skills, "--no-skills"),
            (self.no_prompt_templates, "--no-prompt-templates"),
            (self.no_themes, "--no-themes"),
            (self.no_extensions, "--no-extensions"),
            (self.offline, "--offline"),
            (self.plan_yolo, "--plan-yolo"),
            (self.plan_yolo_into.is_some(), "--plan-yolo-into"),
            (self.dial.is_some(), "--dial"),
            (self.prewalk.prewalk, "--prewalk"),
            (self.advisor, "--advisor"),
            (self.max_time.is_some(), "--max-time"),
            (self.config.is_some(), "--config"),
            (self.theme.is_some(), "--theme"),
            (self.tui_mode.is_some(), "--tui-mode"),
            (self.print_thoughts, "--print-thoughts"),
            (self.verbose, "--verbose"),
            (!self.messages.is_empty(), "a message argument"),
        ];
        chat.chain(run).filter(|(set, _)| *set).map(|(_, flag)| flag).collect()
    }

    /// `--approve` as `Some(true)`, `--no-approve` as `Some(false)`, neither as `None`.
    pub fn trust_override(&self) -> Option<bool> {
        match (self.approve, self.no_approve) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        }
    }

    /// `--models` with blank entries dropped. `None` when the flag is absent. A flag whose entries are
    /// all blank is an empty list, which offers every row, so `--models ''` does not keep `enabledModels`.
    pub fn enabled_models(&self) -> Option<Vec<String>> {
        (!self.models.is_empty()).then(|| {
            self.models
                .iter()
                .map(|pattern| pattern.trim())
                .filter(|pattern| !pattern.is_empty())
                .map(str::to_owned)
                .collect()
        })
    }

    /// `--no-tools`, then `--no-builtin-tools`, then `--tools`; else the settings' `defaultTools`.
    pub fn tool_selection(&self) -> ToolSelection {
        if self.no_tools {
            ToolSelection::AllNone
        } else if self.no_builtin_tools {
            ToolSelection::BuiltinNone
        } else if !self.tools.is_empty() {
            ToolSelection::Only(self.tools.clone())
        } else {
            ToolSelection::Settings
        }
    }

    /// `--allow`, or `--read-only` as `read-only`. `None` leaves the settings' `tools.allow`.
    pub fn allow_policy(&self) -> Option<ToolAllow> {
        self.allow
            .clone()
            .or(self.read_only.then_some(ToolAllow::ReadOnly))
    }
}

/// Expands every `--alias NAME` into the flags the agent directory's `[aliases]` table lists under
/// it, before clap reads the arguments. The `--alias NAME` pair stays where it was, so a subcommand
/// still refuses it, and the alias's flags follow it, so a flag the user also passed comes later and
/// wins. A name no alias answers to, or an alias that reaches itself, fails the launch: an alias
/// that silently expanded to nothing would run a different flag set than the user asked for.
pub fn expand_aliases(argv: Vec<OsString>) -> Result<Vec<OsString>, String> {
    if !argv.iter().any(|arg| alias_flag(arg).is_some()) {
        return Ok(argv);
    }
    let aliases = frank_settings::aliases().map_err(|error| format!("{error:#}"))?;
    expand(argv, &aliases, &mut Vec::new())
}

/// One `--alias NAME` or `--alias=NAME` token: the value as written, and the name. `None` for any
/// other token.
fn alias_flag(arg: &OsString) -> Option<(Option<OsString>, String)> {
    let text = arg.to_str()?;
    if text == "--alias" {
        return Some((None, String::new()));
    }
    let name = text.strip_prefix("--alias=")?;
    Some((Some(arg.clone()), name.to_owned()))
}

/// `expand_aliases` over `argv`, with `stack` holding the aliases being expanded, so a cycle fails
/// instead of looping.
fn expand(
    argv: Vec<OsString>,
    aliases: &std::collections::BTreeMap<String, Vec<String>>,
    stack: &mut Vec<String>,
) -> Result<Vec<OsString>, String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut iter = argv.into_iter();
    while let Some(arg) = iter.next() {
        let Some((written, inline)) = alias_flag(&arg) else {
            out.push(arg);
            continue;
        };
        let (value, name) = match written {
            Some(_) => (None, inline),
            None => {
                let value = iter.next().ok_or("--alias needs an alias name")?;
                let name = value
                    .to_str()
                    .ok_or("--alias takes a name, not bytes")?
                    .to_owned();
                (Some(value), name)
            }
        };
        let Some(flags) = aliases.get(&name) else {
            let known: Vec<&str> = aliases.keys().map(String::as_str).collect();
            return Err(match known.is_empty() {
                true => format!(
                    "no alias named `{name}`; add an `[aliases]` table to the agent directory's settings.toml"
                ),
                false => format!(
                    "no alias named `{name}`; the aliases are {}",
                    known.join(", ")
                ),
            });
        };
        if stack.contains(&name) {
            return Err(format!(
                "alias `{name}` reaches itself: {} -> {name}",
                stack.join(" -> ")
            ));
        }
        stack.push(name.clone());
        let expanded = expand(flags.iter().map(OsString::from).collect(), aliases, stack)?;
        stack.pop();
        out.push(arg);
        out.extend(value);
        out.extend(expanded);
    }
    Ok(out)
}

/// Pi's multi-character short flags, which clap cannot express. Each maps to the long flag that
/// pi accepts at `packages/coding-agent/src/cli/args.ts:147-166`.
const SHORT_ALIASES: [(&str, &str); 8] = [
    ("-nt", "--no-tools"),
    ("-nbt", "--no-builtin-tools"),
    ("-na", "--no-approve"),
    ("-xt", "--exclude-tools"),
    ("-nc", "--no-context-files"),
    ("-ns", "--no-skills"),
    ("-np", "--no-prompt-templates"),
    ("-ne", "--no-extensions"),
];

/// Words a person types for a command that goes by another name, with that command. A noun whose
/// command has a different name is a mistake the edit-distance check cannot see (`settings` is four
/// edits from every subcommand name), so it is listed here.
const COMMAND_NOUNS: &[(&str, &str)] = &[("setting", "config"), ("settings", "config")];

/// The refusal for a first message word that names no subcommand.
fn no_such_command(word: &str, name: &str) -> String {
    format!(
        "`{word}` is not a command; did you mean `{name}`? Run `frank --help` for the list. Pass it after -p to send it as a prompt."
    )
}

/// Every subcommand name and alias `frank` answers to, bar `help`.
fn subcommand_names() -> Vec<String> {
    use clap::CommandFactory;
    let command = Args::command();
    command
        .get_subcommands()
        .filter(|sub| sub.get_name() != "help")
        .flat_map(|sub| {
            std::iter::once(sub.get_name().to_owned())
                .chain(sub.get_all_aliases().map(str::to_owned))
        })
        .collect()
}

/// The subcommand a first message word was probably meant to be. A word with whitespace is a quoted
/// prompt and never matches, and neither does an exact subcommand name, which clap already took.
/// A word of 4 or 5 characters matches within one edit and a longer word within two, against the
/// whole name or against one hyphen-separated part of it (`cliant` finds `acp-client`).
fn mistyped_subcommand<'a>(word: &str, names: &'a [String]) -> Option<&'a str> {
    let word_len = word.chars().count();
    if word_len < 4 || word.contains(char::is_whitespace) {
        return None;
    }
    let limit = if word_len <= 5 { 1 } else { 2 };
    names
        .iter()
        .filter(|name| name.as_str() != word)
        .filter_map(|name| {
            let best = std::iter::once(name.as_str())
                .chain(name.split('-'))
                .filter(|part| part.chars().count() >= 4)
                .map(|part| edit_distance::edit_distance(word, part))
                .min()?;
            let length_gap = name.chars().count().abs_diff(word_len);
            (best <= limit).then_some((best, length_gap, name.as_str()))
        })
        .min()
        .map(|(_, _, name)| name)
}

/// The key of `keys` nearest to `typed` by edit distance; the first one on a tie. A key is compared
/// over as many dotted parts as `typed` has, so `lane` finds a `lanes.…` key.
pub(crate) fn closest_key(typed: &str, keys: &[&str]) -> Option<String> {
    let parts = typed.split('.').count();
    keys.iter()
        .min_by_key(|key| {
            let head = key.split('.').take(parts).collect::<Vec<_>>().join(".");
            edit_distance::edit_distance(typed, &head)
        })
        .map(|key| (*key).to_owned())
}

mod date_forms;
mod edit_distance;

use date_forms::parse_date;

/// Rewrites alias tokens to their long form before clap parses, in value positions too: a short
/// alias given as the value of `--tools` or `--exclude-tools` is rewritten before clap sees it.
/// Tokens after `--` are positional.
fn expand_short_aliases(argv: Vec<OsString>) -> Vec<OsString> {
    let mut out: Vec<OsString> = Vec::with_capacity(argv.len());
    let mut positional = false;
    for token in argv {
        if positional {
            out.push(token);
            continue;
        }
        let text = token.to_str();
        if text == Some("--") {
            positional = true;
        }
        match text.and_then(|t| SHORT_ALIASES.iter().find(|(short, _)| *short == t)) {
            Some((_, long)) => out.push(OsString::from(long)),
            None => out.push(token),
        }
    }
    out
}

fn worker_approvals(value: &str) -> Result<(frank_lanes::children::ApprovalTarget, String), String> {
    serde_json::from_str(value).map_err(|error| error.to_string())
}

fn tool_allow(spec: &str) -> Result<ToolAllow, String> {
    ToolAllow::parse(spec, frank_runtime::tool_table::catalog())
}

/// The `--older-than` value of `frank sessions offload` and `frank todos clear`: whole days with a trailing `d`.
fn older_than_days(text: &str) -> Result<u64, String> {
    text.strip_suffix('d')
        .filter(|count| count.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|count| count.parse().ok())
        .ok_or_else(|| "expected a whole number of days with a trailing d, such as 30d".to_owned())
}

fn session_name(text: &str) -> Result<String, String> {
    let name = text.trim();
    if name.is_empty() {
        return Err("expected a non-empty name".to_owned());
    }
    Ok(name.to_owned())
}

pub(crate) fn max_time(value: &str) -> Result<std::time::Duration, String> {
    let value = value.trim();
    let (number, multiplier) = match value.as_bytes().last() {
        Some(b's') => (&value[..value.len() - 1], 1.0),
        Some(b'm') => (&value[..value.len() - 1], 60.0),
        Some(b'h') => (&value[..value.len() - 1], 3600.0),
        _ => (value, 1.0),
    };
    let seconds = number.parse::<f64>().unwrap_or(f64::NAN) * multiplier;
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err("expected a positive duration, such as 600, 10m, or 1h".into());
    }
    std::time::Duration::try_from_secs_f64(seconds)
        .map_err(|_| "duration is too large".into())
        .and_then(|duration| {
            if duration.is_zero() {
                Err("duration is too small".into())
            } else {
                Ok(duration)
            }
        })
}

pub(crate) fn tui_mode_name(name: &str) -> Result<TuiMode, String> {
    TuiMode::from_name(name)
        .ok_or_else(|| format!("unknown TUI mode '{name}'; valid values: regular, fullscreen"))
}

pub(crate) fn thinking_level(name: &str) -> Result<ThinkingLevel, String> {
    ThinkingLevel::from_name(name).ok_or_else(|| {
        format!(
            "unknown thinking level '{name}'; valid values: off, minimal, low, medium, high, xhigh, max"
        )
    })
}

const WHEN_FORMS: &str = "expected 1..=100000d, 1..=2400000h, today or a date like 2026-10-01";

/// Accepts the time forms `frank usage` takes. The modes layer resolves them against the clock.
pub(crate) fn parse_when(text: &str) -> Result<TimeBound, String> {
    let span_fits = |count: &str, unit_ms: u64, max_count: u64| {
        count.bytes().all(|b| b.is_ascii_digit())
            && count
                .parse::<u64>()
                .ok()
                .and_then(|n| n.checked_mul(unit_ms))
                .is_some_and(|ms| ms > 0 && i64::try_from(ms).is_ok())
            && count.parse::<u64>().is_ok_and(|n| n <= max_count)
    };
    if text == "today" {
        return Ok(TimeBound::Today);
    }
    if let Some(count) = text
        .strip_suffix('d')
        .filter(|count| span_fits(count, 86_400_000, 100_000))
    {
        return Ok(TimeBound::Days(
            count
                .parse()
                .expect("span_fits admits only digits up to the cap"),
        ));
    }
    if let Some(count) = text
        .strip_suffix('h')
        .filter(|count| span_fits(count, 3_600_000, 2_400_000))
    {
        return Ok(TimeBound::Hours(
            count
                .parse()
                .expect("span_fits admits only digits up to the cap"),
        ));
    }
    parse_date(text).ok_or_else(|| WHEN_FORMS.to_owned())
}


