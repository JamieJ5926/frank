//! Remote execution for a `bash` call whose `cwd` names a guest: `user@host:/absolute/path`.
//! The call runs the command through one `ssh`, and the command's own exit status is written to a
//! marker file on the guest, so a dropped transport (an `ssh` exit of 255 with no marker) is never
//! mistaken for the command failing, and a command that really exited 255 keeps its status.
//! A guest that cannot be reached fails the call; it never falls back to running locally.
//!
//! Source: old Frank `crates/frank_iso/src/ssh.rs` (`RemoteSpec`, `normalize_remote`, `EXIT_MARKER`,
//! and the command's marker wrapper), the earlier Frank ssh transport at b134a9536. Reshaped: the bash tool's own read and kill
//! loop drives the local `ssh` process, so this module builds argv and reads the marker only.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use frank_proc::shell_quote;
use tokio::process::Command;

use crate::host::ToolHost;

/// One guest call: the host, where on it the command runs, and what it runs with.
pub struct GuestCall<'a> {
    pub guest: &'a dyn ToolHost,
    pub cwd: &'a Path,
    pub command: &'a str,
    pub env: &'a [(String, String)],
    pub timeout: Option<f64>,
    pub suppress: bool,
}

/// The remote-location syntax, shared by a `bash` call's `cwd`. The `user@` part is required and
/// the path after the colon must be absolute, because a bare `host:/path` cannot be told apart
/// from a Windows drive path. Parsing is lexical: no DNS, no connection, no filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSpec {
    user: String,
    host: String,
    path: String,
}

impl RemoteSpec {
    /// Parses `user@host:/absolute/path`. `None` for anything else, including a local path.
    pub fn parse(text: &str) -> Option<Self> {
        let (head, path) = text.split_once(':')?;
        if !path.starts_with('/') || path.contains('\0') {
            return None;
        }
        let (user, host) = head.split_once('@')?;
        if user.is_empty() || host.is_empty() || !is_token(user) || !is_token(host) {
            return None;
        }
        Some(Self {
            user: user.to_owned(),
            host: host.to_owned(),
            path: normalize_remote(path)?,
        })
    }

    /// The `user@host` ssh destination.
    pub fn destination(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    /// The absolute guest directory, lexically normalized.
    pub fn path(&self) -> &str {
        &self.path
    }
}

fn is_token(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

/// Collapses `//`, drops `.`, and resolves `..` lexically. `None` when `..` escapes above `/`.
fn normalize_remote(path: &str) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            other => out.push(other),
        }
    }
    Some(format!("/{}", out.join("/")))
}

/// Transport policy for one guest, from the settings layer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteConfig {
    /// The ssh program, so a lane can point at a wrapper or a pinned build.
    pub binary: PathBuf,
    /// Seconds `ssh` spends on the TCP connect before it gives up.
    pub connect_timeout_ms: u64,
    /// Milliseconds added to connect_timeout_ms for the cap on reading an exit marker over ssh.
    pub read_cap_slack_ms: u64,
    /// Guest directory the per-call exit marker is written into.
    pub run_dir: String,
    pub cwd: String,
}

/// One ssh invocation: batch mode (no prompt can hang a tool call), a connect timeout, keepalives,
/// `--` so the destination is never read as an option, the destination, then the script.
pub fn ssh_args(spec: &RemoteSpec, script: &str, config: &RemoteConfig) -> Vec<OsString> {
    let connect = config
        .connect_timeout_ms
        .div_ceil(Duration::from_secs(1).as_millis() as u64)
        .max(1);
    vec![
        "-oBatchMode=yes".into(),
        format!("-oConnectTimeout={connect}").into(),
        "-oServerAliveInterval=15".into(),
        "-oServerAliveCountMax=3".into(),
        "--".into(),
        spec.destination().into(),
        script.into(),
    ]
}

/// The remote script: make the run directory, enter the guest path, forget any older marker, run
/// the command, then write its exit status to `marker` and exit with it. A missing marker is what
/// tells a dropped transport from a command that failed.
///
/// The stdin-EOF lease: ssh's stdin is a pipe the client holds open until the command ends. When
/// the connection dies, that pipe reaches EOF and the watcher TERMs, then KILLs, the login shell's
/// process group, so a guest command cannot outlive its client. The watcher ignores TERM so it
/// survives the group TERM to do the KILL. It needs the login shell to lead its own group, which
/// sshd gives a no-pty session; a shell that does not runs unarmed. The first stderr line says which.
pub fn script(
    spec: &RemoteSpec,
    command: &str,
    marker: &str,
    grace_secs: u64,
    config: &RemoteConfig,
) -> String {
    let marker_path = format!("{}/{}", config.run_dir.trim_end_matches('/'), marker);
    format!(
        "mkdir -p {dir} && cd {path} || exit 1; rm -f {marker}; __frank_watch=; \
         if [ \"$(ps -o pgid= -p $$ | tr -d ' ')\" = \"$$\" ]; then \
         exec 3<&0; \
         ( trap '' TERM; exec >/dev/null 2>&1; cat <&3; kill -TERM -$$; sleep {grace}; kill -KILL -$$ ) & \
         __frank_watch=$!; echo 'lease: armed' >&2; \
         else echo 'lease: unarmed: the login shell does not lead its own process group' >&2; fi; \
         ( {command} ) </dev/null; __frank_rc=$?; \
         [ -n \"$__frank_watch\" ] && kill -KILL \"$__frank_watch\" 2>/dev/null; \
         printf '%s' \"$__frank_rc\" > {marker}; exit $__frank_rc",
        dir = shell_quote(&config.run_dir),
        path = shell_quote(spec.path()),
        marker = shell_quote(&marker_path),
        grace = grace_secs,
        command = command,
    )
}

/// The marker file name for one call. `seed` is the call's start in nanoseconds, so two calls in
/// flight never share a marker.
pub fn marker_name(seed: u128) -> String {
    format!("exit-{seed:x}")
}

/// Reads the exit status the remote command wrote, through one `ssh ... cat <marker>`. `None` when
/// the guest is unreachable, the marker is absent, or its contents are not a number.
pub async fn read_exit_marker(
    spec: &RemoteSpec,
    marker: &str,
    config: &RemoteConfig,
) -> Option<i32> {
    let marker_path = format!("{}/{}", config.run_dir.trim_end_matches('/'), marker);
    let args = ssh_args(spec, &format!("cat {}", shell_quote(&marker_path)), config);
    let cap = Duration::from_millis(
        config
            .connect_timeout_ms
            .saturating_add(config.read_cap_slack_ms),
    );
    let mut command = Command::new(&config.binary);
    command.args(&args).stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(cap, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// A guest script that runs `operation` inside the spec's directory, so a relative path an
/// operation carries resolves where the guest work happens.
pub fn in_dir(spec: &RemoteSpec, operation: &str) -> String {
    format!("cd {} && {operation}", shell_quote(spec.path()))
}

/// The ssh program, as the tool spawns it.
pub fn binary(config: &RemoteConfig) -> &Path {
    &config.binary
}
