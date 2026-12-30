use super::*;

/// The guest run directory default. `bash.remote.runDir`'s `SettingMeta` default and the `[remote]` defaults both expand it, so the literal appears once.
macro_rules! remote_run_dir_default {
    () => {
        "/tmp/frank-run"
    };
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BashSettings {
    pub async_threshold_secs: f64,
    pub max_jobs: usize,
    pub job_output_max_bytes: usize,
    pub job_poll_interval_ms: u64,
    pub adopted_poll_ms: u64,
    pub adopted_reap_grace_ms: u64,
    pub job_cancel_settle_secs: f64,
    pub job_wait_default_secs: f64,
    pub job_wait_max_secs: f64,
    pub kill_grace_ms: u64,
    pub default_timeout_secs: f64,
    pub proc_headroom: u64,
    pub wake_on_completion: bool,
    pub max_consecutive_wakes: u64,
    pub run_context_permille: u64,
    pub minify: BashMinifySettings,
    /// Default for a call's `suppressOutput`.
    pub suppress_output: bool,
    pub interceptor_enabled: bool,
    pub interceptor_patterns: Vec<String>,
    /// Bytes of a result over `[tools] maxBytes` kept from the start, before the middle is elided.
    pub result_head_bytes: usize,
    /// Bytes of a result over `[tools] maxBytes` kept from the end.
    pub result_tail_bytes: usize,
    /// Byte cap on one line of a bash result. `0` keeps whole lines.
    pub output_max_columns: usize,
    /// Environment names a local shell or `eval` kernel does not inherit: exact names, or a `*` at the start or end.
    pub withhold_env: Vec<String>,
    /// The directory of `cargo` and `rustc` build shims that local shells and `eval` kernels route through. `~` expands. Empty is off.
    pub build_shims: String,
    /// Bytes read from a command's or job's pipes per read call.
    pub read_chunk_bytes: usize,
    /// Lines of a running `bash` call's newest output its card shows. `0` turns the live tail off.
    pub live_tail_lines: usize,
    /// Bytes of the newest output the live tail reads per update.
    pub live_tail_bytes: usize,
    /// Milliseconds between live tail updates.
    pub live_update_ms: u64,
    pub pty: BashPtySettings,
    pub remote: BashRemoteSettings,
}

/// A `pty: true` run's size and drain grace, from `[bash.pty]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BashPtySettings {
    pub cols: u16,
    pub rows: u16,
    pub reap_grace_ms: u64,
}

/// The ssh transport a `user@host:/path` cwd runs through, from `[bash.remote]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BashRemoteSettings {
    pub binary: String,
    pub connect_timeout_ms: u64,
    /// Milliseconds added to connectTimeoutMs for the cap on reading an exit marker over ssh.
    pub read_cap_slack_ms: u64,
    pub run_dir: String,
    pub cwd: String,
}

/// The bash output minimizer, from `[bash.minify]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BashMinifySettings {
    pub enabled: bool,
    pub repeat_threshold: usize,
}

pub fn check(settings: &Settings) -> Result<()> {
    ensure!(
        settings.get::<BashSettings>().read_chunk_bytes >= 1,
        "bash.readChunkBytes must be at least 1, got {}",
        settings.get::<BashSettings>().read_chunk_bytes
    );
    ensure!(
        settings.get::<BashSettings>().read_chunk_bytes <= READ_CHUNK_BYTES_CEILING,
        "bash.readChunkBytes must be at most {}, got {}",
        READ_CHUNK_BYTES_CEILING,
        settings.get::<BashSettings>().read_chunk_bytes
    );
    ensure!(
        settings.get::<BashSettings>().live_update_ms >= 1,
        "bash.liveUpdateMs must be at least 1, got {}",
        settings.get::<BashSettings>().live_update_ms
    );
    ensure!(
        settings.get::<BashSettings>().live_tail_bytes >= 1,
        "bash.liveTailBytes must be at least 1, got {}",
        settings.get::<BashSettings>().live_tail_bytes
    );
    Ok(())
}

impl Group for BashSettings {
    type Doc = Settings;
    const KEY: &'static str = "bash";
    const ROWS: &'static [SettingMeta] = ROWS;
    /// Background jobs, the bash output bounds and the shell's process cap. Its `minify`, `pty` and
    /// `remote` tables are the group's sub-tables.
    const DEFAULTS: &'static str = concat!(
        r#"# Background bash jobs. maxJobs caps the jobs running at once; jobOutputMaxBytes caps each job's output
# (MAX_OUTPUT_BYTES). asyncThresholdSecs is the foreground window before a command moves to a job (60000 ms).
# wakeOnCompletion and maxConsecutiveWakes are Frank's own values.
# jobPollIntervalMs and jobCancelSettleSecs are Frank's own values; jobWaitDefaultSecs is the default wait
# DEFAULT_WAIT_SECONDS.
asyncThresholdSecs = 60.0
maxJobs = 100
jobOutputMaxBytes = 50000
readChunkBytes = 8192
# The live tail is the newest output a running `bash` call's card shows, refreshed every liveUpdateMs.
# liveTailLines = 0 turns it off.
liveTailLines = 5
liveTailBytes = 4096
liveUpdateMs = 100
jobPollIntervalMs = 50
# adoptedPollMs and adoptedReapGraceMs time a job re-adopted after a restart: its exit-file poll and its leader's reap grace.
adoptedPollMs = 200
adoptedReapGraceMs = 200
jobCancelSettleSecs = 5.0
jobWaitDefaultSecs = 60.0
jobWaitMaxSecs = 120.0
# killGraceMs is the SIGTERM-to-SIGKILL window for a command's or job's leftover children. It also bounds a remote command's lease TERM-to-KILL window.
killGraceMs = 2000
# A `bash` call with no `timeout` moves to a background job after defaultTimeoutSecs instead of being killed; that job gets one more window before it is ended. 0 means no deadline, and a call's own timeout still kills at that limit. 300 is the bash default.
# procHeadroom, when nonzero, caps the shell's soft process limit at the hard limit less this many, so a runaway fork loop fails before the hard limit.
# The default 0 sets no cap: the shell keeps the soft limit the daemon raised.
defaultTimeoutSecs = 300.0
procHeadroom = 0
wakeOnCompletion = true
maxConsecutiveWakes = 0
# runContextPermille is pi's bash-executor cap: 100 parts per thousand of a 200K-token window at
# compaction.charsPerToken 4 is 80000 bytes, which [tools] maxBytes (51200, pi's 50 KiB) caps.
runContextPermille = 100
# Reply to every bash call with one line instead of its output, while the command still runs.
# Old Frank's suppress_output tool argument (earlier Frank b134a9536, frank_shell/src/tool.rs).
suppressOutput = false
interceptorEnabled = false
interceptorPatterns = ['read:^\s*cat\s+', 'grep:^\s*grep\s+', 'grep:^\s*rg\s+', 'find:^\s*find\s+', 'find:^\s*fd\s+', 'edit:^\s*sed\s+-i\b']
# The inline view of a result over [tools] maxBytes: this many bytes from the start and from the
# end stay, with the middle elided. the artifact head and tail sizes (20 KiB
# each), whose spill threshold is the same 50 KiB as [tools] maxBytes.
resultHeadBytes = 20480
resultTailBytes = 20480
# Longest line of a bash result kept, in bytes. the output column limit. 0 keeps whole lines.
outputMaxColumns = 768
# Environment names a local shell does not inherit (an earlier issue). A `*` at the start or end matches any name with that suffix or prefix; an empty list withholds nothing.
withholdEnv = ["*_API_KEY"]
# A directory of `cargo` and `rustc` build shims. When it names an existing directory, every local agent shell and eval kernel routes through it. Empty is off.
buildShims = ""
# The bash output minimizer is off by default. When on, `bash` strips ANSI escapes, keeps the last
# frame of a carriage-return progress line and collapses a run of `repeatThreshold` or more identical
# lines. The spill file keeps the raw output.
[minify]
enabled = false
repeatThreshold = 3

# A `pty: true` call runs under a pseudo-terminal. cols/rows size it; reapGraceMs is old Frank's
# POST_REAP_GRACE_MS (frank_natives/src/terminal.rs).
[pty]
cols = 120
rows = 40
reapGraceMs = 2000

# A `cwd` of `user@host:/absolute/path` runs through ssh. connectTimeoutMs is old Frank's
# DEFAULT_CONNECT_TIMEOUT (frank_iso/src/ssh.rs); runDir holds the per-call exit marker.
[remote]
binary = "ssh"
connectTimeoutMs = 5000
readCapSlackMs = 2000
runDir = ""#,
        remote_run_dir_default!(),
        r#""
cwd = ""
"#
    );
}

/// Largest `bash.readChunkBytes`. It keeps the per-read buffer `vec![0u8; read_chunk_bytes]` in
/// `tools/bash/invoke.rs` from an unchecked allocation.
/// `MAX_READ_CHUNK = 1024 * 1024`.
pub const READ_CHUNK_BYTES_CEILING: usize = 1_048_576;

pub const ROWS: &[SettingMeta] = &[
    SettingMeta {
        id: "bash.asyncThresholdSecs",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "60",
        doc: "Seconds a `bash` command may run in the foreground before it moves to a background job. `0` runs every command in the foreground. The default 60 is the foreground window (60000 ms). The `jobs` tool reads a job's output.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.maxJobs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "100",
        doc: "Most background bash jobs that may run at once. A job that has finished holds no slot, read or not. Past the limit an `async: true` start and a named service fail and name this key, and a plain `bash` call still runs, as a job that does not count toward the limit. A `pty: true` call never counts.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.jobOutputMaxBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "50000",
        doc: "Most bytes of a background job's output kept in its capture file. The first bytes are kept and later output is dropped; a read returns the tail of the capture, cut to `[tools] maxLines`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.jobPollIntervalMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "50",
        doc: "Milliseconds between checks of a background job's state while a `bash` call or the `jobs` tool waits on it.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.adoptedPollMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "200",
        doc: "Milliseconds between checks of a re-adopted background job exit file.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.adoptedReapGraceMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "200",
        doc: "Milliseconds a re-adopted job leader gets to exit before the reap moves on.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.jobCancelSettleSecs",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "5",
        doc: "Seconds a cancelled background job gets to exit after its process group is signalled, before the wait gives up on it.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.jobWaitDefaultSecs",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "60",
        doc: "Seconds a job wait (the jobs wait action, or wait with a jobId) blocks when the call names no time.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.jobWaitMaxSecs",
        category: Category::Tools,
        ty: SettingTy::Float,
        default: "120",
        doc: "The most seconds one wait blocks: a jobs wait, a wait on a jobId, or a wait for seconds. A larger request is clamped to it, and a job is left running.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.killGraceMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds a command's or job's leftover child processes get to exit after SIGTERM, before SIGKILL ends them. A lane's jobs get the same grace when the lane settles. It also bounds a remote command's lease TERM-to-KILL window.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.wakeOnCompletion",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "true",
        doc: "Start a turn when a background bash job settles while the chat is idle. The turn reports the job's outcome to the model. `false` keeps the outcome for the next message you send.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.maxConsecutiveWakes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "0",
        doc: "Most wake turns in a row that background jobs may start without a message from you. `0` means no cap. A message you send resets the count.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.runContextPermille",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "100",
        doc: "Share of the model's context window one `!` run's message to the model may take, in parts per thousand, converted to bytes at `compaction.charsPerToken` and capped at `[tools] maxBytes`. The run's session entry keeps what it kept before: up to `[bash] streamHeadBytes` from the start and `streamTailBytes` from the end, and a longer run is marked truncated. Its transcript row keeps the last 4096 characters. A row with no `contextWindow`, or `0` here, keeps `[tools] maxBytes`. The default 100 gives pi's 50 KiB cap at a 200K-token row, since `[tools] maxBytes` is 51200; pi caps a `!` run with the bash tool's own output cap (bash-executor.ts `truncateTail`, DEFAULT_MAX_BYTES 50 KiB, tail only). See [usage.md](usage.md).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.minify.enabled",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Before a `bash` result is truncated, strip ANSI escape sequences, keep only the last frame of a carriage-return progress line, and collapse a run of identical lines into one line with ` [repeated N times]`, where a `+` after N means a lower bound because the output was longer than the retained window. Off by default. The spill file keeps the raw output. See [bash](tools.md#bash).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.minify.repeatThreshold",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "3",
        doc: "Shortest run of identical lines that collapses when `bash.minify.enabled` is on. A shorter run stays as it is. Must be at least 2.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.suppressOutput",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Reply to every `bash` call with the one line `hook output suppressed: bash` instead of its output, while the command still runs and its exit status is still reported. A call's `suppressOutput` argument overrides it, so a PreToolUse hook can fold one call. Old Frank's `suppress_output` tool argument. See [bash](tools.md#bash).",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.interceptorEnabled",
        category: Category::Tools,
        ty: SettingTy::Bool,
        default: "false",
        doc: "Enable the dedicated-tool command interceptor. See [bash](tools.md#bash).",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.interceptorPatterns",
        category: Category::Tools,
        ty: SettingTy::List("str"),
        default: r#"["read:^\\s*cat\\s+", "grep:^\\s*grep\\s+", "grep:^\\s*rg\\s+", "find:^\\s*find\\s+", "find:^\\s*fd\\s+", "edit:^\\s*sed\\s+-i\\b"]"#,
        doc: "Ordered interceptor rules in tool:regex form. A matching rule refuses bash only when its named tool is active. Patterns use Rust regex syntax. See [bash](tools.md#bash).",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.readChunkBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "8192",
        doc: "Bytes read from a `bash` command's or background job's stdout and stderr pipes per read call. Must be at least 1 and at most 1048576 (`READ_CHUNK_BYTES_CEILING`); a value outside that range fails the settings load and names this key.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.liveTailLines",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "5",
        doc: "Lines of a running `bash` call's newest output its tool card shows, from the end of the output so far. `0` turns the live tail off. The final result replaces the tail when the call settles.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.liveTailBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "4096",
        doc: "Most bytes of a running `bash` call's newest output the live tail reads per update, before it is cut to `bash.liveTailLines`. Must be at least 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.liveUpdateMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "100",
        doc: "Milliseconds between updates of a running `bash` call's live tail. Must be at least 1.",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.resultHeadBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20480",
        doc: "Bytes of a `bash` result kept from the start when the result is cut by `[tools] maxBytes` or `maxLines` and the retained text is longer than this plus `resultTailBytes`: the middle is elided, `[... output omitted ...]` marks it, and the full output is in the spill file. The artifact head size (20 KiB), whose spill threshold is the same 50 KiB as `[tools] maxBytes`. Must be at least 1. See [bash](tools.md#bash).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.resultTailBytes",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "20480",
        doc: "Bytes of a `bash` result kept from the end when the result is cut and its middle is elided. The artifact tail size (20 KiB). Must be at least 1. See [bash](tools.md#bash).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.outputMaxColumns",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "768",
        doc: "Longest line of a `bash` result kept, in bytes. A longer line is cut and marked with an ellipsis, so one minified line cannot fill the window. `0` keeps whole lines. The output column limit. See [bash](tools.md#bash).",
        project_settable: true,
        apply: Apply::NextTurn,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.withholdEnv",
        category: Category::Tools,
        ty: SettingTy::List("str"),
        default: r#"["*_API_KEY"]"#,
        doc: "Environment variable names a local `bash` command, background job, pty run or service does not inherit from Frank's process. An entry with a `*` at its start or end matches every name with that suffix or prefix; any other entry matches its exact name. The default withholds the provider keys, such as `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY` and `GEMINI_API_KEY`. The Python and JavaScript `eval` kernels also drop matching names from the environment they inherit (variables the kernel's own launch adds stay); a kernel that is already running is not restarted when the setting changes. MCP servers and extensions are not affected and inherit the full environment. An empty list withholds nothing, for kernels too. See [bash](tools.md#bash).",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "bash.buildShims",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "A directory of `cargo` and `rustc` shims. When it names an existing directory, every local agent shell (plain, background job, service and pty) and every eval kernel gets it leading its `PATH`, `CARGO` set to its `cargo`, and exported bash functions `cargo` and `rustc` that run the shims, so a build reaches the shim whatever a command does to `PATH`. A remote (ssh) command and the user's own `!` command are not affected. `~` expands to the home directory. Empty turns it off. A project file cannot set it. See [bash](tools.md#bash).",
        project_settable: false,
        apply: Apply::NextTurn,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "bash.pty.cols",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "120",
        doc: "Columns of the pseudo-terminal a `pty: true` call runs under. Clamped to 20..=400.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.pty.rows",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "40",
        doc: "Rows of the pseudo-terminal a `pty: true` call runs under. Clamped to 5..=200.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.pty.reapGraceMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds a `pty: true` call keeps reading after its child exits. A descendant that holds the terminal open delays the reply no longer than this, and a cut is reported as truncated. Old Frank's `POST_REAP_GRACE_MS`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Agent,
    },
    SettingMeta {
        id: "bash.remote.binary",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "ssh",
        doc: "The program a `cwd` of `user@host:/absolute/path` runs the command through. A wrapper script works here, which is how a lane points at a test double.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "bash.remote.connectTimeoutMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "5000",
        doc: "Milliseconds ssh spends connecting to the guest before it gives up. Old Frank's `DEFAULT_CONNECT_TIMEOUT`.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "bash.remote.readCapSlackMs",
        category: Category::Tools,
        ty: SettingTy::Int,
        default: "2000",
        doc: "Milliseconds added to bash.remote.connectTimeoutMs to cap one read of a remote exit marker over ssh. Old Frank's read-cap slack.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "bash.remote.runDir",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: remote_run_dir_default!(),
        doc: "Guest directory the per-call exit marker is written into. The marker holds the command's own exit status, so a dropped transport is told apart from a command that failed.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
    SettingMeta {
        id: "bash.remote.cwd",
        category: Category::Tools,
        ty: SettingTy::Str,
        default: "",
        doc: "Default remote working directory for bash, as user@host:/absolute/path. Empty runs locally. A call's cwd overrides it.",
        project_settable: true,
        apply: Apply::NewAgent,
        scope: Scope::Machine,
    },
];

pub fn value(settings: &Settings, id: &str) -> Option<String> {
    let bash = settings.get::<BashSettings>();
    Some(match id {
        "bash.asyncThresholdSecs" => bash.async_threshold_secs.to_string(),
        "bash.maxJobs" => bash.max_jobs.to_string(),
        "bash.jobOutputMaxBytes" => bash.job_output_max_bytes.to_string(),
        "bash.jobPollIntervalMs" => bash.job_poll_interval_ms.to_string(),
        "bash.adoptedPollMs" => bash.adopted_poll_ms.to_string(),
        "bash.adoptedReapGraceMs" => bash.adopted_reap_grace_ms.to_string(),
        "bash.jobCancelSettleSecs" => bash.job_cancel_settle_secs.to_string(),
        "bash.jobWaitDefaultSecs" => bash.job_wait_default_secs.to_string(),
        "bash.jobWaitMaxSecs" => bash.job_wait_max_secs.to_string(),
        "bash.killGraceMs" => bash.kill_grace_ms.to_string(),
        "bash.wakeOnCompletion" => bash.wake_on_completion.to_string(),
        "bash.maxConsecutiveWakes" => bash.max_consecutive_wakes.to_string(),
        "bash.runContextPermille" => bash.run_context_permille.to_string(),
        "bash.minify.enabled" => bash.minify.enabled.to_string(),
        "bash.minify.repeatThreshold" => bash.minify.repeat_threshold.to_string(),
        "bash.suppressOutput" => bash.suppress_output.to_string(),
        "bash.interceptorEnabled" => bash.interceptor_enabled.to_string(),
        "bash.interceptorPatterns" => bash.interceptor_patterns.join(", "),
        "bash.resultHeadBytes" => bash.result_head_bytes.to_string(),
        "bash.resultTailBytes" => bash.result_tail_bytes.to_string(),
        "bash.outputMaxColumns" => bash.output_max_columns.to_string(),
        "bash.withholdEnv" => bash.withhold_env.join(", "),
        "bash.buildShims" => bash.build_shims.clone(),
        "bash.readChunkBytes" => bash.read_chunk_bytes.to_string(),
        "bash.liveTailLines" => bash.live_tail_lines.to_string(),
        "bash.liveTailBytes" => bash.live_tail_bytes.to_string(),
        "bash.liveUpdateMs" => bash.live_update_ms.to_string(),
        "bash.pty.cols" => bash.pty.cols.to_string(),
        "bash.pty.rows" => bash.pty.rows.to_string(),
        "bash.pty.reapGraceMs" => bash.pty.reap_grace_ms.to_string(),
        "bash.remote.binary" => bash.remote.binary.clone(),
        "bash.remote.connectTimeoutMs" => bash.remote.connect_timeout_ms.to_string(),
        "bash.remote.readCapSlackMs" => bash.remote.read_cap_slack_ms.to_string(),
        "bash.remote.runDir" => bash.remote.run_dir.clone(),
        "bash.remote.cwd" => bash.remote.cwd.clone(),
        _ => return None,
    })
}

/// The env pairs a local shell or eval kernel gets for `bash.buildShims`: none unless `dir` names an
/// existing directory. Then `dir` leads `path`, the PATH the child would otherwise get (`None` when it
/// gets none, so PATH stays unset), `CARGO` names the `cargo` shim, and the bash functions `cargo` and
/// `rustc` call the shims, so a PATH a command reorders still reaches them.
pub fn build_shim_env(dir: &std::path::Path, path: Option<&str>) -> Vec<(String, String)> {
    if dir.as_os_str().is_empty() || !dir.is_dir() {
        return Vec::new();
    }
    let dir = dir.to_string_lossy();
    let shim = |name: &str| format!("{dir}/{name}");
    let mut env = Vec::new();
    if let Some(path) = path {
        env.push(("PATH".to_owned(), format!("{dir}:{path}")));
    }
    env.push(("CARGO".to_owned(), shim("cargo")));
    for name in ["cargo", "rustc"] {
        let quoted = shim(name).replace('\'', r"'\''");
        env.push((
            format!("BASH_FUNC_{name}%%"),
            format!("() {{ '{quoted}' \"$@\"; }}"),
        ));
    }
    env
}
