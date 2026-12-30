use super::*;

/// The one running daemon: where it keeps its files, how long a drain waits, when it exits idle,
/// how long a start waits for ready, how many sessions it runs and how long it keeps them, and
/// whether other commands may start it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DaemonSettings {
    pub dir: String,
    /// The daemon directory the lane verbs and the chat's `task` spawner reach. Empty means `dir`.
    pub lanes_dir: String,
    /// Whether a frank-daemon takes the machine-wide guard file. Agent directories under the temp dir or `/tmp` never take it.
    pub machine_guard: bool,
    /// The file the machine-wide guard lock is taken on. One file per machine, shared by every agent directory.
    pub machine_guard_file: String,
    pub drain_secs: u64,
    /// Chars of a stop signal sender's command line naming the log/restart row; 0 = pid only.
    pub signal_sender_argv_max_chars: usize,
    pub restart_resume_max: u64,
    /// How many resumed lanes a restart launches before it waits for the serve loop to clear `slowStepMs`.
    pub resume_max_concurrent: u64,
    pub schedule_min_interval_secs: u64,
    /// Seconds a schedule's lane may do nothing before the daemon cancels it. 0 is no limit.
    pub schedule_idle_secs: u64,
    /// Seconds since a lane's transcript was last written past which a crash restart does not resume it; it settles revivable for `frank lane revive --batch`. 0 turns the age check off.
    pub restart_resume_max_age_secs: u64,
    pub join_grace_secs: u64,
    pub abort_grace_ms: u64,
    pub idle_exit_secs: u64,
    pub git_gc_secs: u64,
    pub git_gc_retry_secs: u64,
    pub scratch_idle_exit_secs: u64,
    pub idle_tick_ms: u64,
    pub seat_refresh_ms: u64,
    pub generation_stamp_ttl_ms: u64,
    pub reload_min_interval_secs: u64,
    pub reload_ready_secs: u64,
    pub service_restart_secs: u64,
    pub attach_retry_secs: u64,
    pub start_timeout_ms: u64,
    /// Milliseconds the chat waits before its next try when the daemon did not answer. Each miss doubles the pause, up to daemon.redialMaxPauseMs.
    pub redial_pause_ms: u64,
    pub redial_max_pause_ms: u64,
    pub reload_poll_ms: u64,
    pub notify_command: String,
    pub notify_timeout_secs: u64,
    pub heartbeat_secs: u64,
    pub stall_deadline_secs: u64,
    pub stall_sample_max_threads: u64,
    pub stall_sample_secs: u64,
    pub stall_samples_kept: usize,
    pub stall_sample_tool: String,
    pub stall_sample_timeout_secs: u64,
    pub stall_sample_window_hours: u64,
    pub slow_step_ms: u64,
    pub auto_start: bool,
    pub keep_awake: String,
    /// Soft `RLIMIT_NPROC`. 0 means the hard limit.
    pub process_limit: u64,
    pub max_running_turns: usize,
    pub max_queued_turns: usize,
    pub max_queued_steers: usize,
    pub max_queued_steer_bytes: usize,
    pub max_queued_steer_image_bytes: usize,
    pub session_idle_evict_secs: u64,
    /// Return freed heap pages to the OS when a lane settles and when an idle session is evicted.
    pub release_free_pages: bool,
    /// Fewest seconds between two returns of freed memory to the OS. 0 is no gap.
    pub release_free_pages_gap_secs: u64,
    pub session_retention_days: u64,
    pub roots_file: String,
    pub token_file: String,
    /// TCP address the daemon also binds, `ip:port`. Empty opens no port.
    pub listen: String,
    /// TCP connections served at once. Unix-socket connections are not counted. 0 is no cap.
    pub max_connections: usize,
    /// Seconds a TCP connection may sit before a matching hello. 0 waits forever.
    pub hello_timeout_secs: u64,
    /// Seconds one write to a TCP client may stall before the connection is closed. 0 waits forever.
    pub write_timeout_secs: u64,
    /// Failed hellos on one TCP connection before it is closed. 0 never closes for that reason.
    pub max_failed_hellos: u64,
    /// Messages one subscriber channel may hold. 0 is unbounded.
    pub subscriber_queue_depth: usize,
    pub log_max_bytes: u64,
    pub chat_log_file: String,
    pub panel_log_file: String,
    /// NAME=VALUE environment entries the daemon process is started with, for libmalloc knobs.
    /// An empty list starts it with none.
    pub malloc_env: Vec<String>,
    /// NAME=VALUE environment entries the `frank -p` print process is started with; not passed on
    /// to its tool subprocesses. An empty list adds none.
    pub print_malloc_env: Vec<String>,
    /// Names of environment variables the daemon does not inherit. An entry ending in `*` removes every variable whose name starts with the part before the `*`.
    pub clear_env: Vec<String>,
}

impl DaemonSettings {
    /// The window a reattach to a daemon that replaced its own waits for it to answer: twice the start timeout.
    pub fn reattach_wait(&self) -> Duration {
        Duration::from_millis(self.start_timeout_ms.saturating_mul(2))
    }
    /// How long an attach retries a mirror the daemon refuses as busy during a restart's resume hold.
    /// The pause between tries is a fixed one second, set in the chat's connection code.
    pub fn attach_retry(&self) -> Duration {
        Duration::from_secs(self.attach_retry_secs)
    }
    /// Whether the lanes run on a second daemon (`lanes_dir` set). This daemon is then the root daemon:
    /// it serves chats and leaves the pool, refill, schedules, lane resume and peer forwards to that one.
    pub fn lanes_elsewhere(&self) -> bool {
        !self.lanes_dir.is_empty()
    }
    /// The daemon directory the lane endpoint uses: `lanes_dir` when set, else `dir`. `frank lane`
    /// and the chat's `task` spawner both resolve their `DaemonPaths` from this one value.
    pub fn lane_daemon_dir(&self) -> &str {
        if self.lanes_dir.is_empty() {
            &self.dir
        } else {
            &self.lanes_dir
        }
    }
}

pub use frank_fs::home_gone::{is_lane_scoped, is_scratch};

mod env;
pub use env::{env_names_to_clear, parse_malloc_env};

/// The variable through which `frank` tells `frank-print` which names it added from
/// `daemon.printMallocEnv`, comma-joined, so the print process removes them again.
pub const PRINT_MALLOC_MARKER: &str = "FRANK_PRINT_MALLOC_SET";

/// `daemon.printMallocEnv` as the global settings file sets it, else its built-in default. It reads
/// that file without resolving it: no `!command` runs here, so the print process that follows
/// still runs each one exactly once.
pub fn global_print_malloc_env() -> Result<Vec<String>> {
    let app = frank_config::app::load(frank_theme::chat_theme::reject_moved_keys)?;
    let path = frank_config::app::process_agent_dir(&app)?.join(FILE);
    if !crate::safe::active()
        && let Some((path, text)) = layer_text(&path)?
        && let Some(value) = parse_table(&path, &text)?
            .get("daemon")
            .and_then(|daemon| daemon.get("printMallocEnv"))
    {
        return value.clone().try_into().context("daemon.printMallocEnv");
    }
    Ok(defaults()?["daemon"]["printMallocEnv"].clone().try_into()?)
}

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "daemon.dir",
        category: Category::Daemon,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory of the daemon socket, locks, activation record and log. Empty means `daemon/` under the agent directory. A relative path resolves against the agent directory, and `~` expands. A directory deep enough to push the socket path past the kernel's limit puts the socket at `frank-<hash>.sock` under the system temp directory, and the other four files stay here. Global layer only. The directory lock is per directory; the machine guard (`daemon.machineGuard`) covers the machine, so a `daemon.dir` changed while a daemon runs cannot start a second daemon on this machine while the guard is on.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.lanesDir",
        category: Category::Daemon,
        ty: SettingTy::Path,
        default: "",
        doc: "Directory of the daemon that serves the lanes: the `frank lane` verbs and the chat's `task` spawner reach its socket. Empty means `daemon.dir`, so one daemon serves both. Set it to another daemon's directory to run the root chat on `daemon.dir` while its lanes run on a second daemon. A relative path resolves against the agent directory, and `~` expands. Global layer only. Schedules, the inbox and the root's own session stay on `daemon.dir`. Read when a lane command or the chat's spawner starts.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.machineGuard",
        category: Category::Daemon,
        ty: SettingTy::Bool,
        default: "true",
        doc: "A frank-daemon takes one machine-wide guard file at `daemon.machineGuardFile` and refuses to start while another daemon holds it, naming that daemon's pid and agent directory. An agent directory under the OS temp directory or `/tmp` (a scratch daemon: tests, probes, benches) is exempt and never takes the guard, so scratch daemons need no setting. `false` is the owner's explicit off switch for a non-scratch agent directory.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.machineGuardFile",
        category: Category::Daemon,
        ty: SettingTy::Path,
        default: "/tmp/frank-daemon-machine.guard",
        doc: "The file the machine-wide guard lock is taken on. Absolute path. One file per machine: every agent directory on the machine must use the same value.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.drainSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "600",
        doc: "Longest a SIGTERM, SIGINT, SIGHUP, SIGQUIT or wire stop drain waits for running turns before cancelling them and exiting. A stop cancels every lane as it begins and does not wait for one. A second signal exits at once. `frank daemon stop` sends SIGTERM and waits that long for the turns, and a turn still running at the cap is cancelled and the daemon exits; a reload parks each running turn at its next model request up to this cap, `frank daemon restart` sends that reload, and the chat's `/daemon restart` stops with a handover and starts. Every descriptor and session file is on disk either way.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    // doc == docs/settings.md what-cell. `0` = pid only.
    SettingMeta {
        id: "daemon.signalSenderArgvMaxChars",
        category: Category::Daemon, ty: SettingTy::Int, default: "200",
        doc: "Chars of a stop signal sender's command line the daemon names in `daemon.log` and the signal exit's `restarts.tsv` `caller` column. Sender and parent chain to pid 1 cut to this length; `0` names pids only. Read at daemon start.",
        project_settable: false, apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.restartResumeMax",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "40",
        doc: "Most lanes a restart after an unclean daemon exit resumes at once when no handover list names them. The shallowest lanes resume first and the rest settle as revivable, which `frank lane revive --batch` continues; their running background jobs stay alive. The cap is the lanes in their first resumed turn, shared with `frank lane revive --batch`. A clean handover's lanes count against it but are not capped. 0 resumes none, and revive --batch refuses too. Outage-paused lanes that lanes.autoRevive off queues are revived in batches of at most this many.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.restartResumeMaxAgeSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "1800",
        doc: "Seconds since a lane's transcript was last written past which a restart after an unclean daemon exit does not resume it: the lane settles instead (revivable when it saved a session), for `frank lane revive --batch`, and does not spend `daemon.restartResumeMax`. A transcript with no readable time is stale, and so is one stamped more than 60 seconds ahead of the boot's clock. A lane is not stale while a background job runs in its journal or a tool call is still open in its transcript (a non-bash tool or a wait on children writes nothing while it runs): it resumes within the cap like a fresh lane. Past the cap it settles, and a settled lane that saved a session keeps its journal, so its running jobs stay alive for `frank lane revive`. A lane whose session file is gone is not stale either: it fails as not resumed and takes no place under the cap. 0 turns the age check off, so the cap alone decides. The default, 1800 (30 minutes), bounds the busy evidence the revival gate accepts.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.scheduleMinIntervalSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "60",
        doc: "The fewest seconds between two fires of a recurring lane schedule (`frank schedule add --every`). A shorter interval is refused. Read when the daemon starts.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.scheduleIdleSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "600",
        doc: "Seconds a lane started by a schedule may do nothing before the daemon cancels it, so a hung run does not hold back every later fire. The lane's error names the limit and this key. This is idle time, not run time: each event restarts the clock, and a lane is not idle while a tool call, model call, child, background job or build-slot ticket is open, or while it waits for a provider limit. A lane on another machine, a `lanes.workerProcess` lane and a revived lane are not cancelled. 0 is no limit. Read when the daemon starts.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.joinGraceSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "1",
        doc: "Seconds a drain waits, after it cancels the turns and lanes still running when `daemon.drainSecs` runs out, for their tasks to end before the daemon exits.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.abortGraceMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds a drain gives a turn or lane task it has aborted, after the join grace runs out, to reach its end before the daemon stops waiting for its handle.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.idleExitSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "600",
        doc: "Idle seconds after which the daemon exits by itself: the count runs from the last client connection, not from the end of work, so once no client is attached and no work is running, queued or waiting, it exits at its first check after the limit. 0 never exits on idle, except in a scratch or lane-scoped directory, which exits after `daemon.scratchIdleExitSecs` when that is above 0.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.gitGcSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "86400",
        doc: "Seconds between passes of `git gc` on the daemon's repository (its `--cwd`). The first pass runs at daemon start; later passes are this many seconds apart. A scratch daemon (agent directory under the temp directory or `/tmp`) and a lane-scoped one (under `lanes/<lane>/`) never run the pass. A skipped pass is retried after `daemon.gitGcRetrySecs`. A pass is skipped while a process runs whose command line names `frank-factory gate`, `frank-factory.` (run-cache clone paths, `tmp/frank-factory.<pid>`), `frank-factory land`, `frank land`, `land-batch.sh`, `land-branch.sh` or `root-land.sh`, or when the process list cannot be read. 0 disables it.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.gitGcRetrySecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "300",
        doc: "Seconds before a skipped git gc pass is tried again (a gate or landing was running); 0 means use `daemon.gitGcSecs`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.scratchIdleExitSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "20",
        doc: "Idle seconds after which a daemon whose agent directory is under the OS temp directory or `/tmp` exits, when that is sooner than `daemon.idleExitSecs`: the shorter of the two applies. A one-shot run or a test starts such a daemon and has no client to stop it. 0 turns this limit off. A `daemon.idleExitSecs` of 0 (never exit) does not lift it: a scratch daemon with this limit above 0 exits after it even then.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.idleTickMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "500",
        doc: "Milliseconds between idle ticks: the daemon's periodic check that unloads idle sessions, reaps dead owners' process groups and runs the idle-exit check. A value of 0 counts as 1.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.seatRefreshMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Milliseconds between the daemon's checks of its agent directory for a seat file added or edited while it runs: a check that finds the inputs moved reloads them on a blocking thread, and `frank daemon status` lists the new seats after it. A value of 0 counts as 1.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.generationStampTtlMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds a config generation's input stamp is reused before the daemon walks its skills, roles, profiles, prompts and hooks trees again. The spawn, seat lookup and settle paths read the stamp (status reads the held generation instead, refreshed by daemon.seatRefreshMs), so a longer window costs fewer walks; an edit to one of those files reaches the next spawn at most this long after it is written. 0 walks on every read, as before.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.reloadMinIntervalSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "60",
        doc: "Shortest time, in seconds, between the daemon's own-binary reloads. The daemon takes a newer installed binary at once only when this many seconds have passed since it started or last reloaded; a newer binary seen earlier is taken when the interval ends. The installed file is replaced at once either way. 0 reloads at once, as before. It applies only while `reloadBinary` is off; with `reloadBinary` on, the daemon's own reload takes a ready newer build at once. The exec carries the idle time, so the interval throttles reloads but does not extend the idle exit.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.reloadReadySecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "10",
        doc: "Seconds a reloaded image has to reach Ready before the CLI rolls back to `frank-daemon.prev`. A reload onto the same build is never rolled back: it keeps starting. The clock starts at the exec; only a crash before the exec leaves it at the handover. The clock counts to Ready, not to lane resume. The minimum is 1; 0 is rejected.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.serviceRestartSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "5",
        doc: "Seconds the service manager waits before it restarts the daemon after a crash (`frank daemon install-service`: launchd ThrottleInterval, systemd RestartSec). The minimum is 1; 0 is rejected.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.attachRetrySecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "60",
        doc: "Seconds a chat's attach retries while the daemon refuses its first mirror as busy, which it does while a restart's resume hold runs. The chat shows one calm line meanwhile and tries again each second. 0 gives up at once.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.startTimeoutMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "10000",
        doc: "Milliseconds `frank daemon start` waits for the activation record, `activation.json`, to read ready before reporting a failure. A reattach to a daemon that replaced its own waits twice this for the daemon to answer, and lane verbs wait the same way while a reload is in flight.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.redialPauseMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "100",
        doc: "Milliseconds the chat waits before its next try when the daemon did not answer. Each miss doubles the pause, up to daemon.redialMaxPauseMs.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.redialMaxPauseMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "5000",
        doc: "The longest pause between the chat's tries to reach the daemon; see daemon.redialPauseMs.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.reloadPollMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "200",
        doc: "Milliseconds between the status polls of `frank daemon reload` while it waits for the new daemon image to answer. Default 200. Minimum 1.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.notifyCommand",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "",
        doc: "The command the daemon runs, detached with a timeout, when work stops: an unclean previous exit found at start (with its classification), daemon exit or exec-reload, a provider declared down, spend at `lanes.dailyWarnPercent`, disk under `gate.diskFloorGb` at admission. The event text comes on the command's stdin and in `FRANK_NOTIFY_TEXT`. Empty means off.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.notifyTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "5",
        doc: "How long the `daemon.notifyCommand` may run before its process group is killed.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.heartbeatSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "5",
        doc: "How often the daemon stamps `heartbeatMs` into `activation.json`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.stallDeadlineSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "10",
        doc: "Seconds the heartbeat may stop, or a client-bounded request may go unanswered, before the daemon writes a stack sample of itself under `daemon.dir`. One stall gives one sample. The deadline should exceed `daemon.heartbeatSecs`. 0 turns the sampler off.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.stallSampleMaxThreads",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "1000",
        doc: "Linux only: a daemon with more threads than this takes no `gdb` stall sample, and the log line says so. 0 is no limit.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.stallSampleSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "2",
        doc: "Seconds the macOS sample tool (`daemon.stallSampleTool`) records every thread for one stall sample. gdb on Linux samples once and ignores it.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.stallSamplesKept",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "20",
        doc: "Stall sample files kept under `daemon.dir`. The oldest are deleted first. The newest is always kept, so 0 keeps one.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.stallSampleTool",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "",
        doc: "The sampling program a stall sample runs. Empty uses the platform's: macOS `sample` on PATH, called as `<tool> <pid> <secs> -file <path>`; Linux `gdb`, called as `gdb -p <pid> -batch -ex \"thread apply all bt\" -ex detach`, whose stdout is the sample (the daemon names gdb its permitted tracer, so Yama's ptrace_scope 1 does not refuse the attach).",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.stallSampleTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "0",
        doc: "Seconds a stall sample may run, on either platform — Linux `gdb` or macOS `sample` (`daemon.stallSampleTool`) — before a watchdog process kills the sampler and the daemon carries on. On Linux the watchdog resumes the daemon after gdb ends. 0 uses `daemon.stallDeadlineSecs`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.stallSampleWindowHours",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "24",
        doc: "How far back `frank doctor` looks for a stall sample, in hours.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.resumeMaxConcurrent",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "8",
        doc: "Resumed lanes a restart launches before the serve loop may take the next batch. The batch waits for a fresh loop-lag sample under `daemon.slowStepMs`, so the daemon answers `frank status` while the lanes come back. 0 is not allowed; the daemon treats it as 1.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.slowStepMs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "250",
        doc: "Milliseconds one arm of the daemon's serve loop may hold the loop before it logs `slow step arm=<name> ms=<n> lanes=<n> cpu_ms=<n>`. The idle tick logs `loop lag ms=<n> last=<arm> cpu_ms=<n>` when it runs that late. 0 logs every arm.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.autoStart",
        category: Category::Daemon,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether a command may start a daemon on its own. With this on, a chat, a session command (`frank daemon ps`, `send`, `steer`, `cancel` or `attach`) or a `task` call in a print run starts a daemon when none answers. A daemon is due a start when nothing answers. A start from a client that is not the installed binary under `update.binDir`, or whose build differs from it, is refused; a start adopts a daemon that already answers, whatever build it runs. When no `frank-daemon` can be found, a start replaces nothing and a daemon that answers stands. With this off, none of them starts one: each fails and names the missing daemon and `frank daemon start`. `frank daemon start` itself starts a daemon either way, and no start ever replaces a running daemon, whatever build it runs; `frank daemon restart` replaces one with the installed build. `frank lane` never starts one.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.keepAwake",
        category: Category::Daemon,
        ty: SettingTy::Enum(&["off", "lanes", "always"]),
        default: "off",
        doc: "Whether the daemon holds the machine awake, so a sleep does not stop running lanes. `off` holds nothing. `lanes` holds while a turn or a lane is in flight. `always` holds for as long as the daemon runs. The hold is a sleep assertion: `caffeinate` on macOS, `systemd-inhibit` on Linux, and none on other platforms. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.processLimit",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "0",
        doc: "Soft process limit (`RLIMIT_NPROC`) the daemon sets at start, and every lane inherits. `0` means the hard limit. A positive value is `min(hard, this)`. The hard limit is never raised. `frank daemon status` prints the soft limit in force.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.maxRunningTurns",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "32",
        doc: "Turns the daemon runs at once. A turn past this one waits for a slot, so one slow session cannot starve another.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.maxQueuedTurns",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "128",
        doc: "Turns that may wait for a running slot. A turn past this one is refused, so a burst of prompts cannot grow without bound.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.maxQueuedSteers",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "128",
        doc: "How many steers and follow-up messages one session may queue together while a turn runs. A steer past this count is refused with an error naming this key.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.maxQueuedSteerBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "1048576",
        doc: "Total bytes of the text the queued steers and follow-up messages of one session may hold while a turn runs. A steer is measured as its text, after prompt-template and `/skill:` or `/playbook:` expansion, plus the message overhead; its images count against daemon.maxQueuedSteerImageBytes instead. A steer whose text would take them past this, or whose text alone is over this, is refused with an error naming this key.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.maxQueuedSteerImageBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "16777216",
        doc: "Bytes the images of one session's queued steers and follow-up messages may hold while a turn runs: the images of one steer on their own, and all queued images together. A steer whose images are past either is refused with an error naming this key. Text is counted by daemon.maxQueuedSteerBytes only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.sessionIdleEvictSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "300",
        doc: "Idle seconds after which the daemon drops a session's chat from memory. The descriptor and the session file stay, so the next client touch loads the session again. A session with a running turn, an attached client (the panel feed is not one), or an unsettled task child, background job or `persist` service is never evicted, and 0 keeps every chat. A running `session` service does not hold its session: the unload kills it.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.releaseFreePages",
        category: Category::Daemon,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Whether the daemon returns freed heap pages to the OS when a lane settles and when an idle session is evicted. On Linux this is glibc's `malloc_trim`, which walks every arena; glibc otherwise keeps a freed block's pages resident until the process trims them, so a settled lane keeps its memory. Other platforms have no such call and this setting does nothing there. `false` leaves the allocator to its own schedule.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.releaseFreePagesGapSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "1",
        doc: "Minimum seconds between two returns of freed memory to the OS. Requests that arrive inside the gap cause one return when it ends. `0` means no gap. Only used when `daemon.releaseFreePages` is true. Linux only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.sessionRetentionDays",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "30",
        doc: "Days a session may go unused before `frank sessions prune` removes its descriptor. The session file stays, so the session opens again from it. `0` keeps every descriptor. A session that owes a handover turn or a child result is kept whatever its age.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.rootsFile",
        category: Category::Daemon,
        ty: SettingTy::Path,
        default: "roots.toml",
        doc: "File name inside `daemon.dir` holding the root sessions a client can open by label, as a `[[root]]` table list.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.logMaxBytes",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "2000000",
        doc: "Bytes a `daemon.log`, `chat.log` or `panel.log` may hold before it is rotated. Once a write would pass it the file is renamed to the same name plus `.1` (replacing the earlier copy) and a fresh file starts, so each log costs at most twice this on disk. A single line longer than the whole cap is written whole rather than lost.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.chatLogFile",
        category: Category::Daemon,
        ty: SettingTy::Path,
        default: "chat.log",
        doc: "File name inside `daemon.dir` for the chat process log. The chat writes a start line, an exit line, each panic and each self-reload here. Empty is not a name. Global layer only, beside `daemon.log`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.panelLogFile",
        category: Category::Daemon,
        ty: SettingTy::Path,
        default: "panel.log",
        doc: "File name inside `daemon.dir` for the side panel process log. The panel writes a start line, an exit line and each panic here. Empty is not a name. Global layer only, beside `daemon.log`.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.clearEnv",
        category: Category::Daemon,
        ty: SettingTy::List("str"),
        default: r#"["TERN_*", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "TERM_SESSION_ID", "ITERM_SESSION_ID", "WINDOWID", "TMUX", "TMUX_PANE", "SSH_TTY", "LAND_TRANSCRIPT"]"#,
        doc: "Names of environment variables the daemon does not inherit. An entry ending in `*` removes every variable whose name starts with the part before the `*`. The defaults are terminal-pane identifiers that make a terminal close the detached daemon with its tab (an earlier issue). Removed at spawn only: a running daemon keeps its variables through a reload until it restarts.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.mallocEnv",
        category: Category::Daemon,
        ty: SettingTy::List("str"),
        default: r#"["MallocLargeCache=0", "MallocAggressiveMadvise=1", "MallocSpaceEfficient=1"]"#,
        doc: "NAME=VALUE environment entries the daemon process and the chat client are started with, for libmalloc knobs. The default sets two undocumented libmalloc knobs (not in `man malloc`) and MallocSpaceEfficient=1, which keep macOS phys_footprint down after lane churn (an earlier issue). Measured 2026-11-07 with the cost-ramp script --hold-socket, two runs each: a scratch daemon's idle footprint was 18.7 MB in both runs with the default, against 22.6 and 29.0 MB with only the first two knobs; ten settled lanes held 35.8 and 46.8 MB, against 59.0 and 66.3 MB; CPU medians were 174.5 and 175.5 percent. A live daemon read 91 MB footprint (an earlier issue) and 193 MB at the start of the #406 diagnosis (comment 6678795986). A chat client that starts without them re-execs itself with the missing ones, so the daemon and the chat client both run with these entries. `[]` is the control: the daemon and the chat client start with no extra environment. Lane processes inherit these entries. On macOS ps RSS overstates real memory; judge the daemon by footprint_mb (the capacity sample script, the tripwire script).",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.printMallocEnv",
        category: Category::Daemon,
        ty: SettingTy::List("str"),
        default: r#"["MallocMaxMagazines=1"]"#,
        doc: "NAME=VALUE environment entries the `frank -p` print process is started with, for libmalloc knobs; not passed on to its tool subprocesses. A name already set in the environment is left as it is. Read from the global settings file only. `[]` adds none.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.tokenFile",
        category: Category::Daemon,
        ty: SettingTy::Path,
        default: "token",
        doc: "File name inside `daemon.dir` holding the host token. The daemon checks this token on a TCP hello when `daemon.listen` is set, and a running daemon reads the file on each remote hello. It creates the file owner-only (0600) on its first start, and `frank host token --rotate` replaces it. Global layer only: one daemon serves one token.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.listen",
        category: Category::Daemon,
        ty: SettingTy::Str,
        default: "",
        doc: "TCP address the daemon also binds, as `ip:port`. Empty by default, so no port is opened. A client on another device connects with `frank --endpoint tcp://IP:PORT` and presents the host token. Global layer only.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.maxConnections",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "64",
        doc: "TCP connections served at once. Past the cap a new TCP connection gets an error and is closed. Unix-socket connections are not counted. 0 is no cap.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.helloTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "10",
        doc: "Seconds a TCP connection may sit before a matching hello. Then it is closed. 0 waits forever.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.writeTimeoutSecs",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "10",
        doc: "Seconds one write to a TCP client may stall before the connection is closed. A client that stops reading is dropped then. 0 waits forever.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.maxFailedHellos",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "3",
        doc: "Failed hellos on one TCP connection before it is closed. 0 never closes for that reason.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "daemon.subscriberQueueDepth",
        category: Category::Daemon,
        ty: SettingTy::Int,
        default: "256",
        doc: "Messages one subscriber channel may hold. A full queue holds its overflow and merges streamed text, so the connection stays open. 0 is unbounded.",
        project_settable: false,
        apply: Apply::NewProcess,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    Some(match id {
        "daemon.dir" => settings.get::<DaemonSettings>().dir.clone(),
        "daemon.lanesDir" => settings.get::<DaemonSettings>().lanes_dir.clone(),
        "daemon.drainSecs" => settings.get::<DaemonSettings>().drain_secs.to_string(),
        "daemon.signalSenderArgvMaxChars" => settings.get::<DaemonSettings>().signal_sender_argv_max_chars.to_string(),
        "daemon.restartResumeMax" => settings.get::<DaemonSettings>().restart_resume_max
            .to_string(),
        "daemon.resumeMaxConcurrent" => settings
            .get::<DaemonSettings>()
            .resume_max_concurrent
            .to_string(),
        "daemon.restartResumeMaxAgeSecs" => settings
            .get::<DaemonSettings>()
            .restart_resume_max_age_secs
            .to_string(),
        "daemon.scheduleMinIntervalSecs" => settings
            .get::<DaemonSettings>()
            .schedule_min_interval_secs
            .to_string(),
        "daemon.scheduleIdleSecs" => settings.get::<DaemonSettings>().schedule_idle_secs.to_string(),
        "daemon.machineGuard" => settings.get::<DaemonSettings>().machine_guard.to_string(),
        "daemon.machineGuardFile" => settings.get::<DaemonSettings>().machine_guard_file.clone(),
        "daemon.joinGraceSecs" => settings.get::<DaemonSettings>().join_grace_secs.to_string(),
        "daemon.abortGraceMs" => settings.get::<DaemonSettings>().abort_grace_ms.to_string(),
        "daemon.idleExitSecs" => settings.get::<DaemonSettings>().idle_exit_secs.to_string(),
        "daemon.gitGcSecs" => settings.get::<DaemonSettings>().git_gc_secs.to_string(),
        "daemon.gitGcRetrySecs" => settings.get::<DaemonSettings>().git_gc_retry_secs.to_string(),
        "daemon.scratchIdleExitSecs" => settings
            .get::<DaemonSettings>()
            .scratch_idle_exit_secs
            .to_string(),
        "daemon.idleTickMs" => settings.get::<DaemonSettings>().idle_tick_ms.to_string(),
        "daemon.seatRefreshMs" => settings.get::<DaemonSettings>().seat_refresh_ms.to_string(),
        "daemon.generationStampTtlMs" => settings
            .get::<DaemonSettings>()
            .generation_stamp_ttl_ms
            .to_string(),
        "daemon.reloadMinIntervalSecs" => settings
            .get::<DaemonSettings>()
            .reload_min_interval_secs
            .to_string(),
        "daemon.reloadReadySecs" => settings.get::<DaemonSettings>().reload_ready_secs
            .to_string(),
        "daemon.serviceRestartSecs" => settings.get::<DaemonSettings>().service_restart_secs
            .to_string(),
        "daemon.attachRetrySecs" => settings.get::<DaemonSettings>().attach_retry_secs
            .to_string(),
        "daemon.startTimeoutMs" => settings.get::<DaemonSettings>().start_timeout_ms
            .to_string(),
        "daemon.redialPauseMs" => settings.get::<DaemonSettings>().redial_pause_ms
            .to_string(),
        "daemon.redialMaxPauseMs" => settings.get::<DaemonSettings>().redial_max_pause_ms
            .to_string(),
        "daemon.reloadPollMs" => settings.get::<DaemonSettings>().reload_poll_ms.to_string(),
        "daemon.notifyCommand" => settings.get::<DaemonSettings>().notify_command.clone(),
        "daemon.notifyTimeoutSecs" => settings.get::<DaemonSettings>().notify_timeout_secs
            .to_string(),
        "daemon.heartbeatSecs" => settings.get::<DaemonSettings>().heartbeat_secs.to_string(),
        "daemon.stallDeadlineSecs" => settings.get::<DaemonSettings>().stall_deadline_secs
            .to_string(),
        "daemon.stallSampleMaxThreads" => settings
            .get::<DaemonSettings>()
            .stall_sample_max_threads
            .to_string(),
        "daemon.stallSampleSecs" => settings.get::<DaemonSettings>().stall_sample_secs
            .to_string(),
        "daemon.stallSamplesKept" => settings.get::<DaemonSettings>().stall_samples_kept
            .to_string(),
        "daemon.stallSampleTool" => settings.get::<DaemonSettings>().stall_sample_tool.clone(),
        "daemon.stallSampleTimeoutSecs" => settings
            .get::<DaemonSettings>()
            .stall_sample_timeout_secs
            .to_string(),
        "daemon.stallSampleWindowHours" => settings
            .get::<DaemonSettings>()
            .stall_sample_window_hours
            .to_string(),
        "daemon.slowStepMs" => settings.get::<DaemonSettings>().slow_step_ms.to_string(),
        "daemon.autoStart" => settings.get::<DaemonSettings>().auto_start.to_string(),
        "daemon.keepAwake" => settings.get::<DaemonSettings>().keep_awake.clone(),
        "daemon.processLimit" => settings.get::<DaemonSettings>().process_limit.to_string(),
        "daemon.maxRunningTurns" => settings.get::<DaemonSettings>().max_running_turns
            .to_string(),
        "daemon.maxQueuedTurns" => settings.get::<DaemonSettings>().max_queued_turns
            .to_string(),
        "daemon.maxQueuedSteers" => settings.get::<DaemonSettings>().max_queued_steers
            .to_string(),
        "daemon.maxQueuedSteerBytes" => settings
            .get::<DaemonSettings>()
            .max_queued_steer_bytes
            .to_string(),
        "daemon.maxQueuedSteerImageBytes" => settings
            .get::<DaemonSettings>()
            .max_queued_steer_image_bytes
            .to_string(),
        "daemon.sessionIdleEvictSecs" => settings
            .get::<DaemonSettings>()
            .session_idle_evict_secs
            .to_string(),
        "daemon.releaseFreePages" => settings
            .get::<DaemonSettings>()
            .release_free_pages
            .to_string(),
        "daemon.releaseFreePagesGapSecs" => settings
            .get::<DaemonSettings>()
            .release_free_pages_gap_secs
            .to_string(),
        "daemon.sessionRetentionDays" => settings
            .get::<DaemonSettings>()
            .session_retention_days
            .to_string(),
        "daemon.rootsFile" => settings.get::<DaemonSettings>().roots_file.clone(),
        "daemon.tokenFile" => settings.get::<DaemonSettings>().token_file.clone(),
        "daemon.listen" => settings.get::<DaemonSettings>().listen.clone(),
        "daemon.maxConnections" => settings.get::<DaemonSettings>().max_connections.to_string(),
        "daemon.helloTimeoutSecs" => settings
            .get::<DaemonSettings>()
            .hello_timeout_secs
            .to_string(),
        "daemon.writeTimeoutSecs" => settings
            .get::<DaemonSettings>()
            .write_timeout_secs
            .to_string(),
        "daemon.maxFailedHellos" => settings
            .get::<DaemonSettings>()
            .max_failed_hellos
            .to_string(),
        "daemon.subscriberQueueDepth" => settings
            .get::<DaemonSettings>()
            .subscriber_queue_depth
            .to_string(),
        "daemon.logMaxBytes" => settings.get::<DaemonSettings>().log_max_bytes.to_string(),
        "daemon.chatLogFile" => settings.get::<DaemonSettings>().chat_log_file.clone(),
        "daemon.panelLogFile" => settings.get::<DaemonSettings>().panel_log_file.clone(),
        "daemon.mallocEnv" => settings.get::<DaemonSettings>().malloc_env.join(", "),
        "daemon.printMallocEnv" => settings.get::<DaemonSettings>().print_malloc_env.join(", "),
        "daemon.clearEnv" => settings.get::<DaemonSettings>().clear_env.join(", "),
        _ => return None,
    })
}

impl Group for DaemonSettings {
    type Doc = Settings;
    const KEY: &'static str = "daemon";
    const ROWS: &'static [SettingMeta] = ROWS;
    const DEFAULTS: &'static str = r#"# The one running daemon: where it keeps its files, how long a drain waits, when it exits idle,
# how long a start waits for ready, and whether other commands may start it.
dir = ""
# The daemon directory the lane verbs and the chat's task spawner reach; empty means dir.
lanesDir = ""
# A frank-daemon refuses to start while another daemon holds the machine guard; false skips it.
# Agent directories under the OS temp directory or /tmp never take the guard.
machineGuard = true
# The absolute path of the machine guard file. Every agent directory on the machine uses the same one.
machineGuardFile = "/tmp/frank-daemon-machine.guard"
drainSecs = 600
# Chars of a stop signal sender's command line naming the log/restart row; 0 = pid only.
signalSenderArgvMaxChars = 200
restartResumeMax = 40
# How many resumed lanes a restart launches before the serve loop may take the next batch.
resumeMaxConcurrent = 8
# The fewest seconds between two fires of a recurring lane schedule (`frank schedule add --every`). A shorter interval is refused.
scheduleMinIntervalSecs = 60
# Seconds a lane started by a schedule may do nothing, with nothing in flight, before the daemon cancels it; 0 is no limit.
scheduleIdleSecs = 600
# Seconds since a lane's transcript was last written past which a crash restart does not resume it; 0 is off.
restartResumeMaxAgeSecs = 1800
# Seconds a drain waits for the cancelled turns and lanes to end before the daemon exits.
joinGraceSecs = 1
# Milliseconds a drain gives an aborted turn or lane task to end before its handle is left behind.
abortGraceMs = 1000
idleExitSecs = 600
# Seconds between passes of git gc on the daemon's repository (its --cwd), skipped while a gate, land or land-batch process runs (see docs/settings.md); 0 disables.
gitGcSecs = 86400
gitGcRetrySecs = 300
# Idle seconds after which a daemon under the OS temp directory exits, when that is sooner; 0 keeps idleExitSecs.
scratchIdleExitSecs = 20
# Milliseconds between the daemon's idle ticks: unloads, dead-owner reaps and the idle-exit check.
idleTickMs = 500
# Milliseconds between the daemon's checks of its agent directory for a seat file added or edited while it runs.
seatRefreshMs = 1000
# Milliseconds a generation's input stamp is reused before its config trees are walked again; 0 walks on every read.
generationStampTtlMs = 2000
# Shortest seconds between the daemon's own-binary reloads; 0 reloads at once.
reloadMinIntervalSecs = 60
# Seconds a reloaded image has to reach Ready before the CLI rolls back to frank-daemon.prev.
# A reload onto the same build is never rolled back; it keeps starting.
# The clock starts at the exec; only a crash before the exec leaves it at the handover.
reloadReadySecs = 10
# Seconds the service manager waits before it restarts the daemon after a crash (launchd ThrottleInterval, systemd RestartSec).
serviceRestartSecs = 5
# Seconds an attach retries while a restart's resume hold refuses its mirror; 0 gives up at once.
attachRetrySecs = 60
startTimeoutMs = 10000
redialPauseMs = 100
redialMaxPauseMs = 5000
reloadPollMs = 200
# The command run on a daemon event, with the event text on stdin and in FRANK_NOTIFY_TEXT; empty is off.
notifyCommand = ""
notifyTimeoutSecs = 5
# Seconds between the daemon's stamps of heartbeatMs into activation.json.
heartbeatSecs = 5
# Seconds the heartbeat may stop, or a client-bounded request may go unanswered, before the daemon writes a stack sample of itself under dir. One stall gives one sample. The deadline should exceed heartbeatSecs. 0 turns the sampler off.
stallDeadlineSecs = 10
# Linux only: a daemon with more threads than this takes no gdb stall sample. 0 is no limit.
stallSampleMaxThreads = 1000
# Seconds the sample tool records every thread for one stall sample.
stallSampleSecs = 2
# Stall sample files kept under dir. The oldest are deleted first. The newest is always kept, so 0 keeps one.
stallSamplesKept = 20
# The sampling program a stall sample runs. Empty uses the platform's: macOS sample on PATH, Linux gdb.
stallSampleTool = ""
# Seconds the Linux gdb stall sample may run before a watchdog process kills it and the daemon carries on. 0 uses daemon.stallDeadlineSecs.
stallSampleTimeoutSecs = 0
# How far back frank doctor looks for a stall sample, in hours.
stallSampleWindowHours = 24
# Milliseconds one arm of the daemon's serve loop may hold the loop before it logs `slow step arm=<name> ms=<n> lanes=<n> cpu_ms=<n>`. The idle tick logs `loop lag ms=<n> last=<arm> cpu_ms=<n>` when it runs that late. 0 logs every arm.
slowStepMs = 250
autoStart = true
# Whether the daemon holds the machine awake: off, lanes (while a turn or lane runs) or always.
keepAwake = "off"
# Soft RLIMIT_NPROC. 0 means the hard limit.
processLimit = 0
maxRunningTurns = 32
maxQueuedTurns = 128
maxQueuedSteers = 128
maxQueuedSteerBytes = 1048576
maxQueuedSteerImageBytes = 16777216
sessionIdleEvictSecs = 300
releaseFreePages = true
# Minimum seconds between two returns of freed memory to the OS; requests inside the gap cause one return when it ends. 0 = no gap. Only used when releaseFreePages is true; Linux only.
releaseFreePagesGapSecs = 1
sessionRetentionDays = 30
rootsFile = "roots.toml"
tokenFile = "token"
listen = ""
maxConnections = 64
helloTimeoutSecs = 10
writeTimeoutSecs = 10
maxFailedHellos = 3
subscriberQueueDepth = 256
logMaxBytes = 2000000
chatLogFile = "chat.log"
panelLogFile = "panel.log"
# NAME=VALUE environment entries the daemon process starts with: undocumented libmalloc knobs.
mallocEnv = ["MallocLargeCache=0", "MallocAggressiveMadvise=1", "MallocSpaceEfficient=1"]
# NAME=VALUE environment entries the `frank -p` print process starts with; its tool subprocesses do not get them.
printMallocEnv = ["MallocMaxMagazines=1"]
# Names of environment variables the daemon does not inherit; an entry ending in `*` matches every name with that prefix.
clearEnv = ["TERN_*", "TERM_PROGRAM", "TERM_PROGRAM_VERSION", "TERM_SESSION_ID", "ITERM_SESSION_ID", "WINDOWID", "TMUX", "TMUX_PANE", "SSH_TTY", "LAND_TRANSCRIPT"]
"#;
}

