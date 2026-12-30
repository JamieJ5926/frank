//! The `[bash]` settings the shell tool and its host read, and the PTY limits a `pty: true` run uses.

use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::host::remote::RemoteConfig;
use frank_config::text::TextTable;

/// The largest `[bash] maxTimeoutSecs` that load accepts. It is far below the point where
/// `Duration::from_secs_f64` would panic, so a configured ceiling cannot crash the bash tool.
/// `assets/config/app.toml` ships this value; keep the two equal.
pub const MAX_TIMEOUT_SECS_CEILING: f64 = 2_147_483.647;

/// The bash output minimizer's settings. They come from `[bash.minify]` in the settings layers, so
/// `runtime::bash_config_for_settings` sets them and app.toml cannot.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MinifyConfig {
    pub enabled: bool,
    pub repeat_threshold: usize,
}

/// Settings for the bash tool, from `[bash]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BashConfig {
    /// The shell that runs each command. Empty means the unset case: /bin/bash, then bash on
    /// PATH, then sh. A set path must exist and has no fallback.
    pub shell: PathBuf,
    /// The flag that comes before the command text.
    pub shell_flag: String,
    /// The largest timeout a call may ask for, in seconds.
    pub max_timeout_secs: f64,
    /// Where full output goes when a result is truncated. Empty means the agent scratch
    /// directory.
    pub spill_dir: PathBuf,
    /// The start of a spill file's name, before its random part.
    pub spill_file_prefix: String,
    /// The end of a spill file's name, such as `.log`.
    pub spill_file_extension: String,
    /// How long to keep reading output after the shell exits. Background children that inherit
    /// the pipes would otherwise hold the read open.
    pub exit_grace_ms: u64,
    /// Bytes read from the shell's pipes per read call. From `[bash] readChunkBytes`.
    #[serde(skip)]
    pub read_chunk_bytes: usize,
    /// Lines of a running call's newest output its card shows; 0 turns the live tail off. From
    /// `[bash] liveTailLines`.
    #[serde(skip)]
    pub live_tail_lines: usize,
    /// Bytes of the newest output the live tail reads per update. From `[bash] liveTailBytes`.
    #[serde(skip)]
    pub live_tail_bytes: usize,
    /// Milliseconds between live tail updates. From `[bash] liveUpdateMs`.
    #[serde(skip)]
    pub live_update_ms: u64,
    /// How many times `max_bytes` of the newest output are kept once output spills.
    pub tail_retention_multiplier: usize,
    /// Most bytes one command's spill file keeps.
    pub spill_max_bytes: usize,
    /// Most bytes all spill files together may take before the oldest are removed.
    pub spill_max_total_bytes: usize,
    /// Spill files older than this many seconds may be removed.
    pub spill_retain_secs: u64,
    /// Spill files younger than this many seconds are never removed.
    pub spill_protect_secs: u64,
    /// Seconds between sweeps of the spill directory on the daemon's timer.
    pub spill_sweep_secs: u64,
    /// Bytes kept from the start of one command's output, stdout and stderr together.
    pub stream_head_bytes: usize,
    /// Bytes kept from the end of one command's output, stdout and stderr together.
    pub stream_tail_bytes: usize,
    /// Where a background job's captured stdout and stderr go. Empty means `jobs` under the agent
    /// scratch directory.
    pub job_capture_dir: PathBuf,
    /// The end of a job capture file's name, such as `.log`.
    pub job_capture_extension: String,
    /// Host a named service's `ready.port` check connects to when the call names none.
    pub service_ready_host: String,
    /// Seconds a named service's readiness conditions get when the call sets no `ready.timeout`.
    pub service_ready_timeout_secs: f64,
    /// The bash output minimizer, set from the settings layers rather than app.toml.
    #[serde(skip)]
    pub minify: MinifyConfig,
    /// Replace every call's body with the one-line fold by default. From `[bash] suppressOutput`.
    #[serde(skip)]
    pub suppress_output: bool,
    /// The command texts a `pretty.commands` row matches. From `[pretty.commands]` in the settings layers.
    #[serde(skip)]
    pub pretty_matches: Vec<String>,
    /// Whether a call whose command holds a match exports `FRANK_PRETTY=1`. From `pretty.toolCards`.
    #[serde(skip)]
    pub pretty_tool_cards: bool,
    #[serde(skip)]
    pub interceptor_patterns: Vec<(String, String)>,
    /// Bytes of a result kept from the start once the middle is elided. From `[bash]
    /// resultHeadBytes`.
    #[serde(skip)]
    pub result_head_bytes: usize,
    /// Bytes of a result kept from the end once the middle is elided. From `[bash]
    /// resultTailBytes`.
    #[serde(skip)]
    pub result_tail_bytes: usize,
    /// Longest line of a result kept, in bytes. From `[bash] outputMaxColumns`.
    #[serde(skip)]
    pub output_max_columns: usize,
    /// Environment names a local shell does not inherit, as `settings::daemon::env_names_to_clear` reads them. From `[bash] withholdEnv`.
    #[serde(skip)]
    pub withhold_env: Vec<String>,
    /// The directory of `cargo` and `rustc` build shims a local shell routes through, with `~` expanded. Empty is off. From `[bash] buildShims`.
    #[serde(skip)]
    pub build_shims: PathBuf,
    /// The agent-directory env name from app.agentDirEnv, removed from every local shell (an earlier issue).
    #[serde(skip)]
    pub agent_dir_env: String,
    /// Environment pairs every local shell gets: the running daemon's socket path under FRANK_DAEMON_SOCKET (an earlier issue).
    #[serde(skip)]
    pub daemon_env: Vec<(String, String)>,
    /// PTY execution's size and output bounds. From `[bash.pty]` in the settings layers.
    #[serde(skip)]
    pub pty: PtyConfig,
    /// The ssh transport a `user@host:/path` cwd uses. From `[bash.remote]` in the settings layers.
    #[serde(skip)]
    pub remote: RemoteConfig,
}

impl BashConfig {
    pub(crate) fn validate(&self, text: &TextTable) -> Result<()> {
        ensure!(
            self.max_timeout_secs.is_finite()
                && self.max_timeout_secs > 0.0
                && self.max_timeout_secs <= MAX_TIMEOUT_SECS_CEILING,
            "[bash] maxTimeoutSecs must be finite, greater than 0, and at most {}, got {}",
            MAX_TIMEOUT_SECS_CEILING,
            self.max_timeout_secs
        );
        if !self.shell_flag.starts_with('-') {
            let flag = format!("{:?}", self.shell_flag);
            bail!(
                "{}",
                frank_fmt::text::fill(&text.config.bash_shell_flag, &[("flag", &flag)])
            );
        }
        ensure!(
            !self.spill_file_prefix.contains('/'),
            "[bash] spillFilePrefix must not contain '/'"
        );
        ensure!(
            !self.spill_file_extension.contains('/'),
            "[bash] spillFileExtension must not contain '/'"
        );
        ensure!(
            self.tail_retention_multiplier >= 1,
            "[bash] tailRetentionMultiplier must be at least 1"
        );
        ensure!(
            self.spill_max_bytes >= 1,
            "[bash] spillMaxBytes must be at least 1"
        );
        ensure!(
            self.spill_max_total_bytes >= 1,
            "[bash] spillMaxTotalBytes must be at least 1"
        );
        ensure!(
            self.spill_retain_secs >= 1,
            "[bash] spillRetainSecs must be at least 1"
        );
        ensure!(
            self.spill_protect_secs >= 1,
            "[bash] spillProtectSecs must be at least 1"
        );
        ensure!(
            self.spill_sweep_secs >= 1,
            "[bash] spillSweepSecs must be at least 1"
        );
        ensure!(
            self.stream_head_bytes >= 1,
            "[bash] streamHeadBytes must be at least 1"
        );
        ensure!(
            self.stream_tail_bytes >= 1,
            "[bash] streamTailBytes must be at least 1"
        );
        ensure!(
            self.stream_head_bytes <= self.spill_max_bytes,
            "[bash] streamHeadBytes must not exceed spillMaxBytes"
        );
        ensure!(
            !self.job_capture_extension.contains('/'),
            "[bash] jobCaptureExtension must not contain '/'"
        );
        ensure!(
            !self.service_ready_host.trim().is_empty(),
            "[bash] serviceReadyHost must name a host"
        );
        ensure!(
            self.service_ready_timeout_secs.is_finite()
                && self.service_ready_timeout_secs > 0.0
                && self.service_ready_timeout_secs <= self.max_timeout_secs,
            "[bash] serviceReadyTimeoutSecs must be a finite number of seconds greater than 0 and at most maxTimeoutSecs"
        );
        Ok(())
    }
}

/// The `[bash]` section of the app document, which this module owns: parsed and checked here, so
/// the config loader names no bash type. `table` is that section as the document read it; `text`
/// is the app document's text table, which the validation messages come from.
pub fn from_section(table: &toml::Table, text: &TextTable) -> Result<BashConfig> {
    let bash = BashConfig::deserialize(toml::Value::Table(table.clone()))
        .context("parsing [bash] in the app config")?;
    bash.validate(text)?;
    Ok(bash)
}

/// The PTY size and drain grace for one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyConfig {
    /// Columns; clamped to 20..=400.
    pub cols: u16,
    /// Rows; clamped to 5..=200.
    pub rows: u16,
    /// How long the reader gets after the child is reaped before the run returns what it has.
    pub reap_grace_ms: u64,
}

impl Default for PtyConfig {
    fn default() -> Self {
        Self {
            cols: 120,
            rows: 40,
            reap_grace_ms: 2000,
        }
    }
}
