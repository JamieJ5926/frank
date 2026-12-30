use std::path::PathBuf;

/// The limits the spawner passes: every one is a settings key, so the daemon reads no settings
/// file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Longest a drain waits for in-flight work before forcing exit (`daemon.drainSecs`).
    pub drain_secs: u64,
    /// Idle seconds after which the daemon exits; 0 never exits (`daemon.idleExitSecs`).
    pub idle_exit_secs: u64,
    /// Turns the daemon runs at once (`daemon.maxRunningTurns`).
    pub max_running_turns: usize,
    /// Turns that may wait for a running slot (`daemon.maxQueuedTurns`).
    pub max_queued_turns: usize,
    /// Idle seconds after which a session's chat leaves memory; 0 keeps every chat
    /// (`daemon.sessionIdleEvictSecs`).
    pub session_idle_evict_secs: u64,
    /// Days a session may go unused before `frank sessions prune` removes its descriptor; 0 keeps
    /// every descriptor (`daemon.sessionRetentionDays`).
    pub session_retention_days: u64,
    /// Roots file name inside the daemon directory (`daemon.rootsFile`).
    pub roots_file: String,
    /// Host token file name inside the daemon directory (`daemon.tokenFile`).
    pub token_file: String,
    /// Bytes `daemon.log` may hold before it rotates (`daemon.logMaxBytes`).
    pub log_max_bytes: u64,
    /// NAME=VALUE entries the daemon process is spawned with (`daemon.mallocEnv`).
    pub malloc_env: Vec<String>,
    /// Names of environment variables the daemon process does not inherit; a trailing `*` matches a prefix (`daemon.clearEnv`).
    pub clear_env: Vec<String>,
    /// Spacing of the panel feed's document tick, in milliseconds (`panel.sampleMs`).
    pub panel_sample_ms: u64,
    /// What the Devices tab polls (the `[machines]` rows and the `panel.device*` siblings, and `machine.name`).
    pub devices: DeviceConfig,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            drain_secs: 600,
            idle_exit_secs: 600,
            max_running_turns: 32,
            max_queued_turns: 128,
            session_idle_evict_secs: 300,
            session_retention_days: 30,
            roots_file: "roots.toml".to_owned(),
            token_file: super::paths::TOKEN_FILE.to_owned(),
            log_max_bytes: 2_000_000,
            malloc_env: Vec::new(),
            clear_env: Vec::new(),
            panel_sample_ms: 1000,
            devices: DeviceConfig::default(),
        }
    }
}

/// The device settings the spawner passes, because the daemon reads no settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceConfig {
    /// The local row's name (`machine.name`); empty names it `local`.
    pub machine_name: String,
    /// The ssh hosts to poll, in `[machines]` order.
    pub hosts: Vec<String>,
    /// Milliseconds between polls (`panel.devicePollMs`).
    pub poll_ms: u64,
    /// Seconds between reads of the machine's process list (`panel.processPollSecs`).
    pub process_poll_secs: u64,
    /// An ssh poll is cut off after this many milliseconds (`panel.sshTimeoutMs`).
    pub ssh_timeout_ms: u64,
    /// Whole seconds an ssh poll waits to connect (`remote.connectTimeoutSecs`).
    pub ssh_connect_timeout_secs: u64,
    /// The most stderr bytes kept from an ssh poll (`panel.sshStderrBytes`).
    pub ssh_stderr_bytes: usize,
    /// The GPU query command (`panel.nvidiaSmi`).
    pub nvidia_smi: String,
    /// The local machine's gate roster, or `None` when `devices` names no `local` row or its
    /// lock directory does not resolve; the Devices tab then shows no GATE meter.
    pub gate: Option<GateConfig>,
}

/// The local gate: how many slots it has and where a held slot's record link lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateConfig {
    pub slots: u32,
    pub slot_dir: PathBuf,
}

/// Default budget for one SSH probe, in milliseconds.
const DEFAULT_SSH_TIMEOUT_MS: u64 = 15_000;

impl Default for DeviceConfig {
    fn default() -> Self {
        const POLL_MS: u64 = 2000;
        const PROCESS_POLL_SECS: u64 = 10;
        const SSH_CONNECT_TIMEOUT_SECS: u64 = 5;
        const SSH_STDERR_BYTES: usize = 16_384;
        Self {
            machine_name: String::new(),
            hosts: Vec::new(),
            poll_ms: POLL_MS,
            process_poll_secs: PROCESS_POLL_SECS,
            ssh_timeout_ms: DEFAULT_SSH_TIMEOUT_MS,
            ssh_connect_timeout_secs: SSH_CONNECT_TIMEOUT_SECS,
            ssh_stderr_bytes: SSH_STDERR_BYTES,
            nvidia_smi: "nvidia-smi".to_owned(),
            gate: None,
        }
    }
}
