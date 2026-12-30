use super::*;

/// One place the lane refill takes work from. A document of asks has no variant: no feed source reads one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefillSource {
    Github,
    VaultQueue,
    Checklist,
}

impl RefillSource {
    /// The values in the user's order, joined with `separator`.
    pub fn join(sources: &[Self], separator: &str) -> String {
        let names: Vec<&str> = sources
            .iter()
            .map(|source| match source {
                Self::Github => "github",
                Self::VaultQueue => "vault-queue",
                Self::Checklist => "checklist",
            })
            .collect();
        names.join(separator)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LanesSettings {
    pub max_depth: u16,
    pub review_required_passes: u32,
    pub max_total: usize,
    pub root_reserve: usize,
    pub checkout_workers: usize,
    pub cpu_budget_percent: u32,
    pub cpu_sample_secs: u64,
    pub lane_cpu_cap_percent: u32,
    pub max_tool_trees: usize,
    pub tool_nice: u8,
    pub workspace_dir: String,
    pub target_dir: String,
    pub warm_target_dir: String,
    pub scratch_sweep: String,
    pub lane_target_max_gb: u64,
    pub land_state_max_gb: u64,
    pub scratch_clone_roots: Vec<String>,
    pub settle_exclude: Vec<String>,
    pub commit_trailer: String,
    pub review_base: String,
    pub review_paths: Vec<String>,
    pub review_seat: String,
    pub verifier_seat: String,
    pub auto_revive: bool,
    pub retro_auto: bool,
    pub retro_ledger: String,
    pub retro_script: String,
    pub compile_commands: Vec<String>,
    /// The #295 pilot: when true, a read-only lane's turn runs in a `frank -p` child process instead of an in-process Chat. Default off.
    pub worker_process: bool,
    pub refill: bool,
    pub push_on_settle: bool,
    pub pool_land: bool,
    pub refill_seat: String,
    #[serde(default)]
    pub playbook_roles: String,
    pub read_only_seats: Vec<String>,
    pub scratch_write_seats: Vec<String>,
    pub loopback_listen_seats: Vec<String>,
    pub refill_width: String,
    pub refill_priority: String,
    pub refill_load_factor: u32,
    pub refill_max_waiting: u32,
    pub refill_target: u32,
    pub running_target: u32,
    pub refill_retry_ms: u32,
    pub revive_retry_ms: u32,
    pub provider_hold_secs: u64,
    pub refill_tick_secs: u32,
    pub refill_retry_cap: u32,
    pub refill_feed_secs: u32,
    pub refill_feed_command: String,
    pub refill_source: Vec<RefillSource>,
    pub refill_feed_timeout_secs: u32,
    pub refill_max_usd: f64,
    pub refill_max_usage_percent: u32,
    pub refill_max_tokens: u64,
    pub daily_max_usd: f64,
    pub daily_max_tokens: u64,
    pub daily_warn_percent: u64,
    pub daily_spend_refresh_secs: u64,
    pub default_budget: f64,
    pub refill_deny_models: Vec<String>,
    pub keep_settled: usize,
    pub keep_result_days: u64,
    pub worktree_keep_hours: u64,
    pub reclaim_grace_minutes: u64,
    pub keep_lane_ids: Vec<String>,
    pub casualty_keep_secs: u64,
    pub compact_above_bytes: u64,
    pub child_reap_poll_ms: u64,
    pub child_result_wait_secs: u64,
    pub follow_poll_ms: u64,
    pub yield_job_wait_secs: u64,
    pub yield_nudge_rearms: u32,
    pub budget_grace_secs: u64,
    pub yield_nudges: u32,
    pub call_timeout_secs: u64,
    pub land_timeout_secs: u64,
    pub stall_secs: u64,
    pub live_bytes: usize,
    pub big_request_bytes: u64,
    pub request_progress: bool,
    pub notice_command_chars: usize,
    pub short_mail_bytes: usize,
    pub list_page_size: usize,
    pub report_page_bytes: usize,
    pub review_findings_bytes: usize,
    pub report_dir: String,
    pub report_templates: BTreeMap<String, String>,
}
pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "lanes.maxDepth",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "3",
        doc: "Deepest parent chain a lane may be spawned at. The root agent is depth 0. A spawn that would go deeper than this is refused.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.reviewRequiredPasses",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2",
        doc: "The number of reviewer passes a READY head needs before the review gate accepts it; read from settings.toml by the ready-triage script; the default is 2.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.stallSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "90",
        doc: "Seconds a running lane may go without any event (a stream chunk, a tool event or a turn end) before the lane row reads `stalled`. The default is above the longest model silence measured on 40 recent transcripts (p99 26 s; the longest was 67 s over 2746 provider calls). 0 turns the flag off for local lanes. A tool in flight is never stalled, except an open `task` wait that is its only tool in flight, has run this long, and is blocked on a stalled child; that wait reads stalled and names the child. A `task` wait returns a still-running child once a full threshold has passed since the wait opened, with a line naming what the daemon knows from the lane row it reads: thinking on an open request (`inflight_since`), running a tool call, waiting for a build place, or no sign of life. Only the last names `frank lane cancel`; the others say to keep waiting, since a helper may think for minutes. The wait never cancels a child itself. A lane blocked on its own stalled children is not returned. 0 turns that return off. A lane held in the yield loop for children or jobs (no open `task` wait) is never stalled. A mirror lane reads its host's flag while the host answers, and reads stalled once the host has been unreachable for this long. A local lane that stays silent longer than the larger of this and `httpIdleTimeoutMs` (300 s by default) with nothing in flight is ended as failed, naming what it hung on, and auto-revive restarts it once; a lane with a tool, a child, a background job, a provider wait or a pause is never ended. `frank lane list` and `frank status` show the flag. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.liveBytes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "262144",
        doc: "Most bytes of a running lane's message in progress (thinking, reply text and tool arguments together) the daemon keeps for the lane chat. Past it the live rows stop growing until the message ends and the session file replaces them. 0 is no limit.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.bigRequestBytes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "4194304",
        doc: "Bytes sent in one model request above which the lane row reads `big`. 0 turns the flag off.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.requestProgress",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether the panel's Agents tab shows the wait and the sizes of a lane's open model request (`waiting`, `sent`, `rx`).",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.maxTotal",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "200",
        doc: "The most lanes the daemon keeps running at once; a spawn past it is refused, naming `lanes.maxTotal`, until a lane settles. Default 200, the largest clean ramp measured (the 1000-seat ramp record). 0 is unlimited. Separately, a parent's brief width (`task.width.<size>`) caps that parent's running children, and a spawn past it is refused naming that key.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.rootReserve",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2",
        doc: "The slots `lanes.maxTotal` keeps for the root agent. A child lane, a lane that a revive or a wake restarts, and a refill-pool launch are non-root starts, and each stops at `lanes.maxTotal` minus `lanes.rootReserve`. The root agent's own new spawns may take every slot up to `lanes.maxTotal`. 0 turns the reserve off. A value at or above `lanes.maxTotal` leaves no slot for a non-root start. The count covers this daemon only, so a child that auto-placement sends to another daemon is admitted there as a root spawn.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.checkoutWorkers",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "4",
        doc: "The number of workers git's parallel checkout uses when a fresh writer worktree is filled (`-c checkout.workers=N`). 0 means do not pass the flag, so git's own `checkout.workers` setting applies.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.cpuBudgetPercent",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "The most CPU the daemon and its running lanes may use together, in percent of one core (100 is one core, the unit `frank lane list` prints a lane's cpu in). A spawn, by hand or from the refill pool, is refused while the daemon's own CPU plus the lanes' summed CPU is at or above this, and the refusal names this key and the reading; spawns resume when the load falls. The daemon reads the process table every `lanes.cpuSampleSecs`, and only while this or `lanes.laneCpuCapPercent` is set; a spawn is checked against the latest completed read and never waits for one. The figure is the CPU the daemon and its lanes used since the previous read of the process table, so about the last `lanes.cpuSampleSecs` seconds; a process started in that window counts all its CPU over it, a reused pid counts as a new process and an exited process drops out. 0 is off, the shipped value, so nothing changes until it is set. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.cpuSampleSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2",
        doc: "Seconds between reads of the CPU sample that `lanes.cpuBudgetPercent` admission checks. The daemon reads it off its thread in the background, and a spawn is checked against the latest completed read, so it may see a reading one interval old. The reading is the CPU used since the previous read, about the last `lanes.cpuSampleSecs` seconds. The first reading exists after one interval, so a spawn in the first `lanes.cpuSampleSecs` seconds after the daemon starts is not checked against the CPU budget. Read only while `lanes.cpuBudgetPercent` or `lanes.laneCpuCapPercent` is set. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.laneCpuCapPercent",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "The CPU at which a running lane is throttled, in percent of one core (`100` is one core, the unit `frank lane list` prints a lane's cpu in). While this is above 0 the daemon's `lanes.cpuSampleSecs` sample also measures what each running lane's process groups used since the previous read, compilers included. A lane at or above this for two samples in a row has its process groups stopped (SIGSTOP) for one sample, then resumed (SIGCONT) and checked again; a lane still at or above the cap after the resume is stopped again. Each stop writes one line to the lane's transcript and one to the daemon log naming the lane, its CPU percent and this key, and `frank lane list` reads `throttled` while the lane is stopped. Cancelling the lane and stopping or draining the daemon resume its stopped groups. Processes that start a new session and remote builds are not counted. `0` is off, the shipped value. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.keepSettled",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "200",
        doc: "Settled lanes kept hot in the daemon's roster, the newest in admission order. A settled lane past this count leaves the roster and the per-lane maps unless a pin keeps it, and its row moves to `lanes-archive.tsv`; `frank lane show` and `frank lane show --report` still answer for it, and `frank lane revive` restores it. Pins: a child of a running or held parent, an ancestor of a running or held lane, a lane in the `revived_from` chain of a running lane, a lane whose successor is hot, the lane settling now, a held restart casualty, a placed lane whose remote machine was marked unreachable and whose late result has not arrived yet (until the result is recorded, the machine answers without the lane, or the row passes `lanes.keepResultDays`). A value of 0 applies no count cap. A restart casualty held by `lanes.casualtyKeepSecs` (plus `lanes.worktreeKeepHours`) is pinned while held. This key pins roster rows, not lane folders.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.keepResultDays",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "7",
        doc: "Days a settled lane's row stays in the roster, in lanes.tsv and in lanes-archive.tsv, so `frank lane show` and `frank lane show --report` still answer after `lanes.keepSettled` newer lanes have settled. The row holds the state, final report, branch, head sha and transcript path. Past this age a row that no pin under `lanes.keepSettled` keeps is dropped from lanes-archive.tsv when that file is next folded (a fold runs once the file has grown past `lanes.compactAboveBytes`; 0 never folds it). A value of 0 drops a settled row at the next prune, except a row a pin keeps. The default is 7.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.worktreeKeepHours",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "Hours added to `lanes.casualtyKeepSecs` for holding the folder of a restart casualty that will be resumed. An ended lane (completed, failed, cancelled or budget) that is not held and has no lane working in its folder loses the whole folder at settle or within one 60 s retire tick, whatever this value is: unsaved work is saved to a verified git bundle under `<agent_dir>/data/lanes-kept` first, and `frank lane revive` checks out the lane's branch and reapplies `frank/wip/<lane>`. A running or held lane, a lane `lanes.keepLaneIds` names, and a dir a live process names or holds open keep their folder. The row in lanes.tsv is not this lifetime; `lanes.keepResultDays` is.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.reclaimGraceMinutes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "120",
        doc: "Minutes after its newest mtime before a settled lane's folder is reclaimed by the machine's scheduled reclaim run, which reads this value from settings.toml.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.keepLaneIds",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Lane ids (`lane-<n>`) whose folder is kept whole. The daemon's retire, settle and sweep paths never remove the folder of a lane listed here, whatever its outcome. Read from the agent settings.toml global layer, so it holds wherever the daemon is started; a project's `.frank/settings.toml` cannot set it. Empty by default. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.settleExclude",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: "[\".review-scratch*\"]",
        doc: "Git pathspec globs of untracked paths a settled lane's leftover commit leaves out, in addition to `target.partial.*`. A reviewer model's scratch directory is the case. Tracked changes are always saved.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.casualtyKeepSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "86400",
        doc: "Seconds a lane a daemon restart stopped stays in the roster for `frank lane revive --batch`, counted from the restart that marks the lane a casualty (a lane stamped before that stamp existed counts from its transcript's last write). Past that age the lane is pruned like a finished lane. While held, such a lane is not counted against `lanes.keepSettled`. A value of 0 holds none, so a casualty is pruned like a finished lane. The default is a day: a peer swarm runner keeps a stopped or crashed roster member 24 hours (its swarm server, line 170), and a person who finds a daemon restart in the morning still has the lanes.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.compactAboveBytes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1048576",
        doc: "Size at which lanes.tsv is rewritten with one row per lane while the daemon runs. A start always folds a file that holds more than one row for a lane. A rewrite waits for twice the size the last one left, if that is larger. A value of 0 rewrites only at a start.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.followPollMs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "200",
        doc: "Milliseconds between the lane roster polls a `task` call makes while a child runs. The key is read on a daemon that does not name `lane_follow` (an older daemon), and on a daemon that names it when that daemon answers Running for a lane it does not hold. A value of 0 counts as 1. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.childReapPollMs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds between polls of a lane's children and background jobs while they are still settling: a finished lane's held chat, and a yield seat's turn that ends with children or jobs running. A value of 0 counts as 1.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.childResultWaitSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds a finished child's result waits for a yield seat that ended its turn without a yield while other children still run. The time counts from the first undelivered result; then one wake turn delivers every result that is waiting. With no child running the seat is woken at once. 0 wakes it only when no child runs.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.yieldJobWaitSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "3600",
        doc: "Seconds one of a yield seat's background jobs may run while its turn waits for it. The wait holds whether or not the seat has yielded: an accepted yield with a job still running keeps the lane open until the job settles, so the job is not stopped with the lane (a yield's children are not waited for after it). A job still running past this bound is stopped, and its output reaches the lane in a wake turn, which carries on; the lane does not fail. 0 waits with no limit.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.yieldNudgeRearms",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1",
        doc: "Extra nudges after the first for a yield seat that stops without calling `yield`; each needs new tool calls since the previous nudge. 0 sends one nudge only. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.budgetGraceSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "120",
        doc: "Seconds a lane may run past its wallSecs after it is sent the budget warning at 90 percent of that budget, to write what it has and report. The run is cut when the grace ends. 0 cuts at wallSecs with no warning. A lane run as a worker process (`lanes.workerProcess`) is cut at wallSecs with no warning and no grace.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.yieldNudges",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2",
        doc: "The most times in total the daemon asks a lane that stopped with text, without calling yield, to call yield before it ends the lane with 'ended without a yield'. After the first ask, a further ask needs tool progress since the last one (lanes.yieldNudgeRearms caps those). 0 asks never. The default is 2.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.callTimeoutSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds one daemon call waits for the daemon's answer before it fails: a lane runtime's calls to a peer machine's daemon, and a chat's task board calls.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.landTimeoutSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "1200",
        doc: "Seconds the auto-lander may run before the settle stops waiting for it (`task.autoLand` and the daemon's top-level settle). A landing that re-gates a stale branch runs a full gate inside it: 1132 s is the p99 of the measured gates (gate-steps.tsv), so the default covers that tail. A lander still running at the limit is killed with its process group; the child's verdict reads `did not finish`. 0 is not allowed.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.maxToolTrees",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "400",
        doc: "The most bash tool process trees one frank process runs at once (foreground, pty, async jobs, services); a call past it waits up to its timeout. Each separate frank process has its own count. Hooks, MCP and LSP servers and the `!` shell are not counted. Must be at least 1; `0` fails the settings load. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.toolNice",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "The nice level lane tool processes run at (bash, grep, find, cargo that a lane's tool call starts), 0 to 19; 0 disables. On macOS any level also sets the darwin background policy. The daemon, the chat and the panel stay at normal priority. Read when the next agent is built.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.commitTrailer",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The `Co-authored-by:` line appended as the last commit trailer of every lane commit, for example `Co-authored-by: Name <email>`. Empty adds no trailer. Read at each lane commit, so the next lane commit takes a new value. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.workspaceDir",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory where lane worktrees live. Empty means `lanes/` under the agent directory. A relative path resolves against the agent directory, and `~` expands. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.targetDir",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "The warm cargo target `frank update` builds into when `update.targetDir` and `lanes.warmTargetDir` are empty. Empty, with no `gate.home` set, leaves that build in `target` under the update worktree. Lanes do not build into it: a write lane sets no target, so cargo builds in the `target` of its own worktree, or of the checkout when it is not isolated, and a read-only lane builds in `tmp/target` under its lane dir. Same path rules as `lanes.workspaceDir`, but a relative `lanes.targetDir` or `lanes.warmTargetDir` is taken under the update worktree. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.warmTargetDir",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "",
        doc: "The warm cargo target `frank update` builds into when `update.targetDir` is empty. Empty uses `lanes.targetDir`. Lanes do not build into it. The gate itself reads `BUILD_WARM_TARGET` or `$LAND_STATE/target`, not this key: set `BUILD_WARM_TARGET` to this path when it is not the default. Same path rules as lanes.targetDir. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.scratchSweep",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The command the daemon runs once, on its own thread, after it starts, to delete landed scratch (`/tmp/frank-scratch/<Name>` units whose branch landed or whose lane no longer runs) and to stop the scratch daemons that pin them. A first word with a `/` that is relative resolves against the daemon's working directory, and a command whose program does not exist is skipped without a log line, so a relative repository script sweeps nothing from a daemon started outside that checkout. The command runs with `FRANK_CODING_AGENT_DIR` set to the daemon's agent directory, so `frank lane list` inside it asks this daemon. The last line it prints goes to `daemon.log` as `scratch sweep: ...`. In Frank's own scratch script, `clean --min-interval 60` skips the sweep when another started less than 60 minutes ago, so scratch daemons that start often do not each walk the scratch root. Empty, the default, turns the sweep off: no sweep runs. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.laneTargetMaxGb",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "20",
        doc: "Total size in GiB of lane cargo targets (`<lane>/wt/target`, any directly in `<lane>`, and any in `<lane>/tmp` or `<lane>/scratch*`) under the lanes root the daemon keeps: after it starts, and then about once an hour on its heartbeat (`daemon.heartbeatSecs` 0 means at start only), on a thread of its own, it removes cargo's output from the oldest idle targets until the total is under this bound (outside `wt` only cargo's own files go, and every other file stays). A target that a running process names or a running lane uses, or with files git tracks, stays. 0 leaves the targets unbounded. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.landStateMaxGb",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "6",
        doc: "Size cap for the land state folder ($LAND_STATE else /tmp/frank-land). tools/tmp-reclaim.py's pass removes soft-kept scripted pairs oldest first while the folder is over it; in-use, newest, origin/main, live, installed and recently built pairs are never removed. 0 means no cap. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.scratchCloneRoots",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Directories whose direct children holding a git clone or linked worktree may be deleted by scratch clean.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.reviewBase",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "origin/main",
        doc: "The git ref a lane's own commits are counted from. `frank lane check` lists the files changed by the commits in `<reviewBase>..<head>`, merges skipped, to decide whether the lane needs a reviewer child.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.reviewPaths",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Path prefixes a lane's own changes may touch that the user sees. A changed file that starts with one of these entries needs a reviewer child, as does a change to two or more crates. A directory entry ends with `/`. Empty, the default, names none: a project lists its own paths in its `.frank/settings.toml`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.reviewSeat",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "reviewer",
        doc: "The seat a direct child lane must hold for `frank lane check` to name it as the review of its parent. A child of another seat does not count. It is also the seat that the `task.panels.reviewer` panel spawns: a child's `reviewers:` line renders only when that child's `spawns` permits this seat.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.verifierSeat",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "verifier",
        doc: "The seat of the post-landing verifier. The install's verifier run spawns one post-install verifier lane per landed code unit on this seat, and the daemon has no queue that moves a landed pool unit to `needs-verify`, so nothing is queued. The verifier seat's settled lanes each get one `verdict` row and lane report written when the lane settles; reviewer lanes keep their verdict in `review_runs`.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.autoRevive",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the daemon restarts a lane that settles failed (a provider error, a turn error, ended without yield, a dropped task or a killed worker) once, on the model it ran on, as a new lane whose row names `revivedFrom`. Never a fallback model. A daemon-restart end, a cancelled lane, a lane holding children, a lane an auto-revive or an operator's `frank lane revive` made, a lane with a successor is not restarted; a `task` child is restarted too, keeping its agent identity, and a message to it goes to its newest lane; a credit, capacity, off or unreachable outage waits in the revive queue. A lane that stops or hands in still owing its todo list settles failed and is not restarted. A scheduled run that reports BLOCKED settles failed and is not restarted. A provider outage batch still revives such a lane once the provider answers. With it off, the lanes a provider outage pauses are queued in memory and revived in batches once the provider answers again (`daemon.restartResumeMax`).",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.retroAuto",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the daemon runs the lane retro, `lanes.retroScript`, for each lane that settles with a transcript. The run is on its own thread and never delays the settle.",
        project_settable: true,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.retroLedger",
        category: Category::Lanes,
        ty: SettingTy::Path,
        default: "~/.frank/agent/retros.tsv",
        doc: "The ledger the lane retro appends to, passed to `lanes.retroScript` as `RETROS`. `~` expands to the home directory, and a relative path resolves against the daemon's working directory. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.retroScript",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The script the daemon runs with `python3` each time a lane settles with a transcript, as `<script> --settled --lane <id> --lanes <daemon lanes.tsv>`. A relative path resolves against the update worktree (`update.worktreeDir`, kept at the installed build commit by `frank update`) when the file exists there, else against the daemon's project directory, the --cwd it was started with; an absolute path is unchanged. Empty, the default, runs no script. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.compileCommands",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: r#"["cargo", "rustc"]"#,
        doc: "Command names whose processes, and every process they started, the lane CPU and memory report counts apart as compile work (`frank lane list` `cpu` and `rss`, `frank usage --sessions`). A name matches the last path part of the process's command.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.workerProcess",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "false",
        doc: "The #295 pilot: when true, a read-only lane that is not resumed runs its turn as a child process, `frank -p --mode json --allow read-only --model <lane model>`, with the job context and the task on stdin and the lane's cwd, instead of an in-process Chat. The child keeps a session file, so its calls count toward the day's spend ceilings. The child's last assistant text becomes the lane output and its usage the lane spend; a non-zero exit or a signal death settles the lane Failed with the stderr tail. The lane's wall cap ends the child at its deadline and the lane settles budget. Not carried over yet: a steer sent to a running child lane is accepted but not delivered; the child has only read, grep, find and ls; a seat's wallSecs does not clamp the child; the lane's spend caps are not enforced while it runs, and the daily ceilings are checked only when it is admitted. Default off, which leaves the lane path unchanged. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refill",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Whether the daemon keeps the program's lane pool full: a pass runs at daemon start, after each lane settles and every `lanes.refillTickSecs`, and each pass launches at most one unit: the next `pending` unit of the orch store `program.store` names, as an isolated write lane on `lanes.refillSeat`, with the unit's brief file as its goal, and the unit's state moves to `running`. With `lanes.refillTarget` above 0 a pass launches only while the pool's lanes are under that target. A unit launches only while the machine has room, judged from measurements rather than a count: the 1-minute load average stays under `lanes.refillLoadFactor` times the thread count, and free disk on the build volume stays over `gate.diskFloorGb`. A unit that launches while every build slot is taken waits in the build-slot script and its bash call stays open as a running job; after `bash.asyncThresholdSecs` (default 60) the model gets a still-running result, so a long wait costs model turns. Needs `program.store`; without it nothing launches. Read again from the settings files at the start of each pass, so an edit counts at the next pass with no daemon restart; a launch already started when it is turned off finishes; a settings file that does not load holds the pool. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.pushOnSettle",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "At a write lane's settle, whether its branch `frank/lane/<id>` is pushed to `origin` when it holds commits past the sha it started on (a lane that added none pushes nothing, and a read-only lane never pushes), so a lane whose worktree is lost keeps its work on the remote. The push never forces: a rejected or failed push is logged and the settle goes on. `false` keeps the branch local. Read at each settle. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.poolLand",
        category: Category::Lanes,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the daemon lands a pool unit's lane when it settles. With true (the shipped value) a pool unit's READY head is landed by the daemon: a STALE head whose merge is clean is re-merged and gated once through the batch lander, and the unit closes `landed` with the sha; a refusal closes it `failed` with the reason in the `note` column of units.tsv (`frank orch unit list` prints it last). With false a pool lane is not landed; it closes done or failed by its outcome as before. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillLoadFactor",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "8",
        doc: "How many times the thread count the 1-minute load average may reach before a refill holds the next unit: the ceiling is the thread count x this key, 96 on the 12-thread host the default was measured on, which is the load about 20 units and their builds produce. 0 leaves the load unchecked, the way `lanes.maxTotal = 0` leaves the lane count. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillMaxWaiting",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "How many units may be blocked in the build-slot script (a live ticket in the slot queue) before refill holds the next pending unit. 0 is off, the shipped value, so a unit still launches with every slot taken. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillTarget",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "How many distinct top-level units the pool keeps running: a pass launches the next pending unit only while fewer than this many hold a pool slot, so the pool fills one unit per tick (`lanes.refillTickSecs`) and a lane's settle tops it up. A pool lane is a top-level (parentless) lane whose label is a unit of the orch store; a row with a parent is skipped. Each distinct top-level unit counts once however many rows carry its label. A lane a person or a chat started under a unit's id counts toward that unit's one count, since the pool adopts and settles a unit by its label; a lane under any other label does not. A lane placed on another machine counts. A slot is held by a live running lane, by a lane an outage parked for an automatic revive, and by a restart casualty the store still holds running for a resume; a cancelled, completed or failed lane with no revive queued frees its slot. The count is taken at each pass. A lane already running above a lowered target is not cancelled. 0 is off, the shipped value: a pass launches one unit, as before. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.runningTarget",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "The number of running lanes wanted, a displayed goal only: it launches and refuses nothing and is separate from `lanes.refillTarget`. Above 0, the facts line of `frank status` shows the running count against it, and `N short` while under. 0, the default, means no target. Global layer only.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.reviveRetryMs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "30000",
        doc: "How long a revive of paused lanes waits after one was refused (a pause, `lanes.maxTotal`, the width cap, the daily ceiling, the disk floor) before the queue tries its head again. The refused lanes stay queued in order meanwhile. 0 retries on the next tick. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.providerHoldSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "600",
        doc: "How long a lane held on a provider at capacity waits for the provider before it fails. The hold retries on the provider probe interval (accounts.transientCooldownMs). 0 turns the hold off: the lane fails at once, as before. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.refillRetryMs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "30000",
        doc: "How long after a settle that could not launch (no room, a store error, a lost claim, a failed launch) the pool tries the next pending unit again, so a pool that runs dry while the machine says wait comes back without waiting for another lane to settle. 0 never re-arms. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillWidth",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The `task` width a pool-launched unit's lane runs under: `small`, `med` or `max`, the width its brief states and the cap on the children it may run (`task.width.<name>` workers at once; a spawn past it is refused naming that key). Empty, the shipped value, leaves the unit's lane with no width, the way today's pool launches it, so the default `med` applies. Use `small` for overnight runs. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillPriority",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The `[priority.<level>]` level a pool-launched unit's lane runs at. The level's `build` value is exported to the lane as `BUILD_PRIORITY`, the priority its build-slot calls run at. Empty, the shipped value, gives the lane no priority, the way today's pool launches it. Any other value must name a level a `[priority.<level>]` table defines, or settings load fails. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillSeat",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "frank",
        doc: "The seat a refill lane runs as. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.scratchWriteSeats",
        category: Category::Lanes,
        ty: SettingTy::List("seat name"),
        default: "[\"verifier\"]",
        doc: "Seat names among `lanes.readOnlySeats` whose lanes may write shell files only under their scratch folder: `<lane folder>/tmp` inside a lane, `gate.scratchRoot` outside one. On such a seat the OS sandbox built by `bash_sandbox` (`crates/frank-runtime/src/write_scope.rs`) makes the scratch folder the only writable place for shell commands, and grants no network endpoint. An empty or relative `gate.scratchRoot` gives no allowance; the root itself is read from the global layer plus the launch-time `--profile`/`--config` overlays (operator-trust), never a project layer, so a project-layer value does not widen the allowance. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.loopbackListenSeats",
        category: Category::Lanes,
        ty: SettingTy::List("seat name"),
        default: "[]",
        doc: "Seat names whose lane bash sandbox may listen on and connect to TCP ports of this Mac, for example for the servers a verifier starts. Empty by default, so no seat may listen until you name it here. A listed seat may accept TCP connections on any address of this Mac, so a server it binds to `0.0.0.0` can be reached from the local network, and it may connect to any TCP service on this Mac; binding to `127.0.0.1` keeps a server local. To turn it on for `verifier`, put `loopbackListenSeats = [\"verifier\"]` under `[lanes]` in the global `settings.toml`. macOS only: Linux bubblewrap has its own network namespace. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.readOnlySeats",
        category: Category::Lanes,
        ty: SettingTy::List("seat name"),
        default: "[\"explorer\",\"researcher\",\"reviewer\",\"diagnose\",\"verifier\"]",
        doc: "Seat names whose lanes may not build. A bash command that runs `cargo` from such a seat is refused, naming the seat, before it reaches the build-slot script, so the lane takes no build slot and no gate lock, unless the command is one of the plain read-only forms: `cargo --version`, `cargo -V`, `cargo --help`, `cargo -h`, `cargo help ...`, `cargo metadata ...`, `cargo tree ...`, `cargo <subcommand> --help`, `cargo <subcommand> -h` or `cargo install --list`, past an optional `+toolchain` word, with no quotes, backslashes, substitutions, redirects, comments or wrappers. A command that only searches or prints may name `cargo` in its arguments, as in `git grep 'cargo build'`, under the conditions in `docs/lanes.md`. Any other command that mentions `cargo` is refused, too. One build-slot form per seat may pass the lane shell, in a command with no redirect or pipe, whose holder starts with that seat's prefix: the `reviewer` `build-slot.sh review-<name> cargo test ...`, and the `verifier` `build-slot.sh verify-<name> cargo test`, `cargo check` or `cargo build`. Whether the slot then runs that build is the slot's own decision. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillTickSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "30",
        doc: "Seconds between the daemon's level-triggered top-up of the program's lane pool: each tick launches the next pending unit, one at most, while the pool has room (and, with `lanes.refillTarget` above 0, while its lanes are under the target), so a unit that could not launch at the last settle is picked up without waiting for another settle and a pool fills to its target one unit per tick. The pool is also topped up at daemon start and after each settle. 0 turns the tick off. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillRetryCap",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2",
        doc: "How many launch failures a refill unit may take before refill stops trying it: a unit whose launch fails this many times stays `pending` and refill skips it. Each failed launch, each pool lane that settles its unit failed (a cancel excepted), and each unit whose lane dies with no settle (a `running` unit with no live lane, or an `in-flight` one) is counted in `refill-attempts.tsv` next to `units.tsv`; a daemon restart that strands a running unit is not counted. `refill-bridge.py` requeues a failed unit only while the count is below this key. 0 leaves the cap off, so a unit is retried without limit. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillFeedSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "Seconds between the daemon's run of `lanes.refillFeedCommand`, which fills the orch store the pool reads from. `0` is off, the shipped value. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillFeedCommand",
        category: Category::Lanes,
        ty: SettingTy::Str,
        default: "",
        doc: "The shell command the daemon runs every `lanes.refillFeedSecs` seconds from its `--cwd`, on a thread of its own, with the agent directory set as the daemon's. Empty is off, the shipped value. The shipped refill bridge script takes `--queue <store> --frank <binary>` and adds one unit per open GitHub issue with a label in `includeLabels` and none in `excludeLabels`, each brief written by the brief writer `briefWriter` names in `tools/refill-filters.json`, so a setting names the store the pool reads (`program.store`) must point at, and a store the bridge refuses (`tools/refill-filters.json`) is an error the command's last line reports. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillSource",
        category: Category::Lanes,
        ty: SettingTy::List("github, vault-queue or checklist"),
        default: "[]",
        doc: "Where the refill feed takes its work, in order. `github` is the open issues labelled ready with p0 to p3, less the exclusions in the refill filters file; `vault-queue` is the rows of the vault's launch queue marked as needing the user; `checklist` is the open rows of the master checklist. Any other value fails the settings load with the allowed names. `[]`, the shipped value, leaves the choice to the feed command. The daemon exports the list, comma-joined, to `lanes.refillFeedCommand` as FRANK_REFILL_SOURCE; the queue feeder script serves all three values, the refill bridge script only `github`. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillFeedTimeoutSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "600",
        doc: "Seconds one run of `lanes.refillFeedCommand` may take before its process group is killed; the next interval starts the next run. `0` counts as 1. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillMaxUsd",
        category: Category::Lanes,
        ty: SettingTy::Float,
        default: "0",
        doc: "USD of priced model spend the refill pool may reach in one local day before it pauses until the next local midnight. Spend is the `frank usage` rollup for the local day, in nano-USD converted to USD. A window with no priced calls has no USD to count, and the token cap alone applies. 0 leaves the spend unchecked. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillMaxUsagePercent",
        category: Category::Lanes, ty: SettingTy::Int, default: "0",
        doc: "Points of the highest account usage window the local day may climb before the refill pauses until the next local midnight. A reset drop does not count. The forecast shows a Refill row on the usage axis. 0 is off. A pause only: lanes are never refused. Global layer only: the daemon reads no project layer.", project_settable: false, apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.refillMaxTokens",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "Input plus output tokens the refill pool may reach in one local day before it pauses until the next local midnight. The count is the `frank usage` rollup for the local day. 0 leaves the tokens unchecked. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.dailyMaxUsd",
        category: Category::Lanes,
        ty: SettingTy::Float,
        default: "0",
        doc: "USD of priced model spend the whole daemon may reach in one local day. A new lane is refused at 100 percent with a message naming this key. Running lanes are never cancelled. 0 is off. With `metrics.enabled` false and a ceiling set, a new lane is refused with a message naming `metrics.enabled`. Spend comes from the same `frank usage` rollup `lanes.refillMaxUsd` reads, from completed calls only: a call still in flight is not counted, and the finished calls of a running lane are in its session file and count. A burst of spawns before any call completes can overshoot; the bound is `lanes.defaultBudget` per lane times `lanes.maxTotal` (0 for either is unlimited). Admission may use a value up to `lanes.dailySpendRefreshSecs` old; while a spend refresh is locked the last good same-day reading is reused and the cap still applies to it, and a locked refresh with no good reading and any other failure stay fail-closed. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.dailyMaxTokens",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "0",
        doc: "Input plus output tokens the whole daemon may reach in one local day. A new lane is refused at 100 percent with a message naming this key. Running lanes are never cancelled. 0 is off. With `metrics.enabled` false and a ceiling set, a new lane is refused with a message naming `metrics.enabled`. The count is the same `frank usage` rollup `lanes.refillMaxTokens` reads. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.dailyWarnPercent",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "80",
        doc: "The percent of `lanes.dailyMaxUsd` or `lanes.dailyMaxTokens` at which the daemon logs one notice per day per key. `frank status` shows the spend line whenever a ceiling is set, not only at this percent. Above 100 is treated as 100; 0 warns at 0 percent, so the first admission of each day logs the notice, and it does not mean off. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.dailySpendRefreshSecs",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "10",
        doc: "How old, in seconds, the cached day spend may be before the daemon refreshes it in the background. The index is read off the daemon's thread, one refresh at a time; admission and `frank status` use the cached value until the refresh lands, so admission may use a value up to this old; while a spend refresh is locked the last good same-day reading is reused and the cap still applies to it. A locked refresh with no good reading and any other failure stay fail-closed. A value of 0 leaves no reading fresh enough, so every spawn under a ceiling is refused, except that a locked refresh still reuses the last good same-day reading. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.defaultBudget",
        category: Category::Lanes,
        ty: SettingTy::Float,
        default: "0",
        doc: "USD cap given to a lane whose own request names no budget. 0 means none. Read from the setup (profile) the lane runs under, else the global file; a project file cannot set it.",
        project_settable: false,
        apply: Apply::Live,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "lanes.refillDenyModels",
        category: Category::Lanes,
        ty: SettingTy::List("str"),
        default: "[]",
        doc: "Model prefixes a refill unit must not run on. Before a unit is claimed the refill seat is resolved the way a spawn resolves it; a unit is skipped and left pending when the resolved `provider/id` or its bare model id starts with an entry. Global layer only: the daemon reads no project layer.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.noticeCommandChars",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "60",
        doc: "The number of characters of a job's command the stopped-jobs notice keeps. A lane that settles with background jobs still running names each one in its report as `<id> `<command>``, the command cut to this length.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "lanes.reviewFindingsBytes",
        category: Category::Lanes,
        ty: SettingTy::Int,
        default: "2048",
        doc: "The most bytes of a reviewer child's findings a refused landing carries. A reviewer that returned anything but a PASS verdict has its report quoted into the refusal line and the refused unit's note, cut to this length on a character boundary, so one refusal cannot flood a landing log.",
        project_settable: true,
        apply: Apply::NewProcess,
        scope: Scope::Agent,
    },
];
impl Group for LanesSettings {
    type Doc = Settings;
    const KEY: &'static str = "lanes";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# Daemon lanes: the limits on the lane tree and its slots, the lane worktree dir, the warm cargo target, and the review rule `frank lane check` applies.
maxDepth = 3
reviewRequiredPasses = 2
maxTotal = 200
# Slots of maxTotal kept for the root agent: a child lane, a lane a revive or a wake restarts, or a refill-pool launch starts only while the running lanes are under maxTotal minus this. 0 is off.
rootReserve = 2
# Workers git's parallel checkout uses when a fresh writer worktree is filled; 0 leaves git's own checkout.workers in effect.
checkoutWorkers = 4
# Percent of one core the daemon and its running lanes may use together; a spawn past it is refused naming this key. 0 is off.
cpuBudgetPercent = 0
# Seconds between reads of the CPU sample the budget checks; read in the background, never on the daemon thread.
cpuSampleSecs = 2
# Percent of one core at which a running lane is throttled; 0 is off.
laneCpuCapPercent = 0
# Settled lanes `frank lane list` and the panel show; older ones stay in the roster for `frank lane show`. A value of 0 lists every settled lane the roster holds.
keepSettled = 200
# Days a settled lane's row (state, report, branch, head sha, transcript path) stays in the roster and in lanes.tsv. A value of 0 drops it at the next prune.
keepResultDays = 7
# Hours added to lanes.casualtyKeepSecs for holding the folder of a restart casualty that will be resumed. An ended lane (completed, failed, cancelled or budget) that is not held and has no lane working in its folder loses the whole folder at settle or within one 60 s retire tick, whatever this value is: unsaved work is saved to a verified git bundle under <agent_dir>/data/lanes-kept first, and frank lane revive checks out the lane's branch and reapplies frank/wip/<lane>. A running or held lane, a lane lanes.keepLaneIds names, and a dir a live process names or holds open keep their folder.
worktreeKeepHours = 0
# Minutes after its newest mtime before the scheduled reclaim run deletes a settled lane's folder.
reclaimGraceMinutes = 120
# Lane ids (`lane-<n>`) whose folder is kept whole: no retire, settle or sweep removes anything in it. Read from the agent settings.toml global layer, so it holds wherever the daemon is started. Empty by default. Global layer only.
keepLaneIds = []
# Seconds a lane a daemon restart stopped stays listed for revive --batch, counted from the restart that marks it; a value of 0 holds none.
casualtyKeepSecs = 86400
compactAboveBytes = 1048576
# Milliseconds between polls of a lane's children and background jobs while they are still settling: a finished lane's held chat, and a yield seat's turn that ends with children or jobs running. A value of 0 counts as 1.
childReapPollMs = 1000
# Seconds a finished child's result waits for a yield seat that ended its turn without a yield while other children still run, counted from the first undelivered result; one wake turn then delivers all of them. 0 wakes the seat only when no child runs.
childResultWaitSecs = 60
# Milliseconds between the lane roster polls a `task` call makes while a child runs. The key is read on a daemon that does not name `lane_follow` (an older daemon), and on a daemon that names it when that daemon answers Running for a lane it does not hold. A value of 0 counts as 1. Global layer only.
followPollMs = 200
# Seconds one of a yield seat's background jobs may run while its turn waits for it. A job still running past it is stopped, and its output reaches the lane in a wake turn, which carries on; the lane does not fail. 0 waits with no limit.
yieldJobWaitSecs = 3600
# Extra nudges after the first for a yield seat that stops without calling yield; each needs new tool calls since the previous nudge. 0 sends one nudge only.
yieldNudgeRearms = 1
# Seconds a lane may run past its wallSecs after it is sent the budget warning at 90 percent of that budget, to write what it has and report. The run is cut when the grace ends. 0 cuts at wallSecs with no warning. A lane run as a worker process (`lanes.workerProcess`) is cut at wallSecs with no warning and no grace.
budgetGraceSecs = 120
# The most times in total the daemon asks a lane that stopped with text, without calling yield, to call yield before it ends the lane with 'ended without a yield'. After the first ask, a further ask needs tool progress since the last one (lanes.yieldNudgeRearms caps those). 0 asks never.
yieldNudges = 2
# Seconds one daemon call waits for the daemon's answer before it fails.
callTimeoutSecs = 30
# Seconds the auto-lander may run before the settle stops waiting for it.
landTimeoutSecs = 1200
# Seconds a running lane may go without any event before its row reads `stalled`. A tool in flight is never stalled, except an open `task` wait that is its only tool in flight, has run this long, and is blocked on a stalled child. A lane held in the yield loop for children or jobs (no open `task` wait) is never stalled.
stallSecs = 90
# Most bytes of a running lane's message in progress (thinking, reply text and tool arguments together) the daemon keeps for the lane chat. Past it the live rows stop growing until the message ends and the session file replaces them. 0 is no limit.
liveBytes = 262144
# Bytes sent in one model request above which the lane row reads `big`; 0 turns the flag off.
bigRequestBytes = 4194304
# Whether the panel's Agents tab shows the wait and sizes of a lane's open model request.
requestProgress = false
# Characters of a job's command the stopped-jobs notice keeps in a lane's report.
noticeCommandChars = 60
# Bytes of a reviewer child's findings a refused landing carries.
reviewFindingsBytes = 2048
# Bytes below which a lane report is coalesced with the other short reports that settle in the same second.
shortMailBytes = 300
# Default rows `frank lane list` prints per page; 0 prints every row.
listPageSize = 25
# Default bytes `frank lane show --report` prints per page; 0 prints the whole report.
reportPageBytes = 8192
# Folder each settled lane's report file is saved under. Empty saves none.
reportDir = ""
# Template file per deliverable kind, filled into the lane's brief under `# Report`.
reportTemplates = {}
# The most bash tool process trees one frank process runs at once; a call past it waits up to its timeout. At least 1.
maxToolTrees = 400
toolNice = 0
workspaceDir = ""
targetDir = ""
warmTargetDir = ""
scratchSweep = ""
laneTargetMaxGb = 20
landStateMaxGb = 6
scratchCloneRoots = []
settleExclude = [".review-scratch*"]
commitTrailer = ""
reviewBase = "origin/main"
reviewPaths = []
reviewSeat = "reviewer"
verifierSeat = "verifier"
autoRevive = true
retroAuto = true
retroLedger = "~/.frank/agent/retros.tsv"
retroScript = ""
compileCommands = ["cargo", "rustc"]
refill = false
# At a write lane's settle, push `frank/lane/<id>` to origin when it holds commits origin/main lacks; never forced.
pushOnSettle = true
# Whether the daemon lands a pool unit's lane when it settles; false leaves pool lanes unlanded.
poolLand = true
# The #295 pilot: when true, a read-only lane's turn runs in a `frank -p` child process instead of an in-process Chat. Default off.
workerProcess = false
refillLoadFactor = 8
# How many units may block in the build slot before refill holds the next unit; 0 is off.
refillMaxWaiting = 0
# How many pool lanes the pool keeps running; 0 is off, one launch per pass.
refillTarget = 0
# The number of running lanes wanted; `frank status` shows how far under it the machine is. Display only; 0 is no target.
runningTarget = 0
refillRetryMs = 30000
# How long a revive of paused lanes waits after a refusal before the queue tries its head again; 0 retries on the next tick.
reviveRetryMs = 30000
# Seconds a lane held on a provider at capacity waits for the provider before it fails; 0 fails it at once.
providerHoldSecs = 600
refillTickSecs = 30
refillRetryCap = 2
# Seconds between the daemon's run of refillFeedCommand, which fills the orch store the pool reads; 0 is off.
refillFeedSecs = 0
# The shell command the feed runs every refillFeedSecs seconds from the daemon's --cwd; empty is off.
refillFeedCommand = ""
# Where the feed takes its work: github, vault-queue, checklist. Empty leaves the choice to refillFeedCommand.
refillSource = []
# Seconds one feed run may take before its process group is killed.
refillFeedTimeoutSecs = 600
refillSeat = "frank"
readOnlySeats = ["explorer", "researcher", "reviewer", "diagnose", "verifier"]
scratchWriteSeats = ["verifier"]
loopbackListenSeats = []
refillWidth = ""
refillPriority = ""
refillMaxUsd = 0
refillMaxUsagePercent = 0
refillMaxTokens = 0
# USD of priced model spend the whole daemon may reach in one local day; a new lane is refused at 100 percent, running lanes are never cancelled. 0 is off.
dailyMaxUsd = 0
# Input plus output tokens the whole daemon may reach in one local day; a new lane is refused at 100 percent. 0 is off.
dailyMaxTokens = 0
# The percent of dailyMaxUsd or dailyMaxTokens at which the daemon logs one notice per day per key. Above 100 is treated as 100.
dailyWarnPercent = 80
# How old, in seconds, the cached day spend may be before the daemon refreshes it in the background. Admission may use a value up to this old; while a spend refresh is locked the last good same-day reading is reused and the cap still applies to it. A locked refresh with no good reading and any other failure stay fail-closed.
dailySpendRefreshSecs = 10
# USD cap given to a lane whose own request names no budget. 0 means none.
defaultBudget = 0
refillDenyModels = []
"#;
}
