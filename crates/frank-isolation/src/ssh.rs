//! SSH isolation backend: run a workload on a remote guest host.
//!
//! The writable view of a lane lives on another machine. `lower` is the
//! read-only source tree on this host, `merged` is a local directory that
//! receives the fetched remote state, and the workload executes in the remote
//! lane directory. `merged` is therefore a materialised mirror, refreshed by
//! [`IsolationBackend::diff`], not a live working tree.
//!
//! The guest is a separate kernel, so no OS confinement is applied to it: a
//! destructive command there cannot reach the host filesystem. What this
//! backend changes is where the workload runs.
//!
//! An unreachable guest is [`IsoError::Unavailable`] with a reason, never a
//! silent local fallback. [`resolve`](super::resolve) skips it and continues
//! down the candidate list.

use std::{
    ffi::OsString,
    future::Future,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use super::remote_path::RemoteSpec;
use super::{BackendKind, Diff, IsoError, IsoFuture, IsoResult, IsolationBackend, ProbeResult};
use super::{default_diff, ownership, ssh_sync};
use frank_config::isolation::IsolationSettings;
use frank_proc::process_groups::{Pgid, kill_group};
use frank_proc::shell_quote;

/// OpenSSH's own exit code for a transport-level failure.
const SSH_TRANSPORT_EXIT: i32 = 255;

/// Connection and transport policy for one guest.
#[derive(Debug, Clone)]
pub struct SshConfig {
    /// `user@host` plus the guest directory lane trees are created under.
    pub spec: RemoteSpec,
    /// Private key. [`SshBackend::probe`] rejects an unreadable one, so a
    /// missing key is an `Unavailable` backend rather than a transport error
    /// at first use.
    pub key: PathBuf,
    pub port: u16,
    pub connect_timeout: Duration,
    /// Hard cap on one remote command's wall time.
    pub exec_cap: Duration,
    /// Seconds added to `connect_timeout` for the local ceiling of a
    /// reachability probe.
    pub probe_grace: Duration,
    /// Wall-clock allowance for `ssh -O check`, which never opens a connection.
    pub control_grace: Duration,
    /// `ControlPath`, from `isolation.ssh.controlPath`. Empty turns connection sharing off.
    pub control_path: PathBuf,
    pub strict_host_key: StrictHostKey,
}

/// Host-key policy. First contact is trust-on-first-use because the guest's
/// key is not known before it is booted; `Pinned` is the steady state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictHostKey {
    AcceptNew,
    Pinned,
}

impl SshConfig {
    /// Build the guest config from `isolation.ssh`. Host, base and key have no
    /// default, so each one unset is `Unavailable` naming the key to set.
    pub fn from_settings(settings: &IsolationSettings) -> IsoResult<Self> {
        let ssh = &settings.ssh;
        if ssh.host.is_empty() {
            return Err(IsoError::unavailable("isolation.ssh.host is not set"));
        }
        if ssh.base.is_empty() {
            return Err(IsoError::unavailable("isolation.ssh.base is not set"));
        }
        let key = match ssh.key.as_deref() {
            Some(key) if !key.is_empty() => PathBuf::from(key),
            _ => return Err(IsoError::unavailable("isolation.ssh.key is not set")),
        };
        let location = format!("{}@{}:{}", ssh.user, ssh.host, ssh.base);
        let spec = RemoteSpec::parse(&location).ok_or_else(|| {
            IsoError::unavailable(format!(
                "isolation.ssh.user, isolation.ssh.host and isolation.ssh.base must form \
                 user@host:/absolute/path, got {location}"
            ))
        })?;
        let control_path = frank_fs::path_utils::expand_tilde(&ssh.control_path)
            .map_err(|e| IsoError::unavailable(format!("isolation.ssh.controlPath: {e}")))?;
        Ok(Self {
            spec,
            key,
            port: ssh.port,
            connect_timeout: Duration::from_secs(settings.connect_timeout_secs),
            exec_cap: Duration::from_secs(settings.exec_cap_secs),
            probe_grace: Duration::from_secs(settings.probe_grace_secs),
            control_grace: Duration::from_secs(settings.control_grace_secs),
            control_path,
            strict_host_key: StrictHostKey::AcceptNew,
        })
    }

    /// Remote lane directory for `lane`, a direct child of [`Self::spec`]'s
    /// path. Refuses a lane name that would escape or nest.
    pub fn lane_path(&self, lane: &str) -> IsoResult<String> {
        if lane.is_empty() || lane.contains('/') || lane.starts_with('.') {
            return Err(IsoError::other(format!("invalid lane id {lane:?}")));
        }
        self.spec
            .join(lane)
            .ok_or_else(|| IsoError::other(format!("lane {lane:?} escapes {}", self.spec.path())))
    }

    fn control_path_template(&self) -> String {
        self.control_path.to_string_lossy().into_owned()
    }
}

/// `ssh` followed by `args`, each shell-quoted, for a caller that runs the
/// result through a shell or hands it to another program.
fn ssh_words(args: &[OsString]) -> String {
    let mut out = String::from("ssh");
    for arg in args {
        out.push(' ');
        out.push_str(&shell_quote(&arg.to_string_lossy()));
    }
    out
}

/// Outcome of one remote command.
#[derive(Debug, Clone)]
pub struct RemoteOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    /// The guest ran the command and wrote its exit marker. False means the
    /// transport failed and the command's own result is unknown.
    pub completed: bool,
}

impl RemoteOutput {
    pub fn success(&self) -> bool {
        self.completed && self.status == 0
    }
}

/// Builds and runs OpenSSH invocations against one configured guest, so every
/// caller shares one timeout, keepalive, and multiplexing policy.
#[derive(Debug, Clone)]
pub struct SshTransport {
    cfg: SshConfig,
}

impl SshTransport {
    pub fn new(cfg: SshConfig) -> Self {
        Self { cfg }
    }

    pub fn config(&self) -> &SshConfig {
        &self.cfg
    }

    /// Base `ssh` argv: identity pinned, batch mode, keepalives, connect
    /// timeout, and multiplexing, then the `user@host` destination. Entry points
    /// add their own `-O`/`-M` flags.
    fn base_args(&self) -> Vec<OsString> {
        let mut args = self.option_args();
        args.push(self.cfg.spec.destination().into());
        args
    }

    /// The `ssh` options of [`Self::base_args`] without the destination.
    fn option_args(&self) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec!["-i".into(), self.cfg.key.clone().into_os_string()];
        args.push("-oBatchMode=yes".into());
        args.push("-oIdentitiesOnly=yes".into());
        let host_key = match self.cfg.strict_host_key {
            StrictHostKey::AcceptNew => "accept-new",
            StrictHostKey::Pinned => "yes",
        };
        args.push(format!("-oStrictHostKeyChecking={host_key}").into());
        args.push(
            format!(
                "-oConnectTimeout={}",
                self.cfg.connect_timeout.as_secs().max(1)
            )
            .into(),
        );
        // A silent guest is noticed within 15s x 3 rather than hanging a call.
        args.push("-oServerAliveInterval=15".into());
        args.push("-oServerAliveCountMax=3".into());
        let cp = self.cfg.control_path_template();
        if cp.is_empty() {
            // Sending nothing would leave a ControlPath from the user's ssh_config in force.
            args.push("-oControlPath=none".into());
        } else {
            args.push("-oControlMaster=auto".into());
            args.push(format!("-oControlPath={cp}").into());
            args.push("-oControlPersist=10m".into());
        }
        args.push("-p".into());
        args.push(self.cfg.port.to_string().into());
        args
    }

    /// The `ssh` invocation as one shell-quoted command string, for the `tar`
    /// stream pipeline, which runs it as a command and then hands it the remote
    /// command.
    pub fn ssh_command_string(&self) -> String {
        ssh_words(&self.base_args())
    }

    /// The `ssh` options as one shell-quoted command string with no
    /// destination, for `rsync -e`. rsync adds the host itself from its remote
    /// spec, so a destination here would reach ssh twice.
    pub fn ssh_options_string(&self) -> String {
        ssh_words(&self.option_args())
    }

    /// One remote command line, no retry. The wall cap is `exec_cap +
    /// connect_timeout`, enforced locally. `completed` is inferred from the
    /// exit status alone, so a guest command that genuinely exits 255 looks
    /// the same as a dropped transport here. [`RemoteChild::wait`] reads the
    /// exit marker to tell the two apart.
    pub async fn raw(&self, remote_cmd: &str) -> IsoResult<RemoteOutput> {
        let mut args = self.base_args();
        args.push(remote_cmd.into());
        let cap = self.cfg.exec_cap + self.cfg.connect_timeout;
        match run_ssh_capped(&args, cap).await {
            Ok(out) => Ok(RemoteOutput {
                status: out.status,
                stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                completed: out.status != SSH_TRANSPORT_EXIT,
            }),
            Err(CappedExit::TimedOut) => Err(IsoError::other(format!(
                "remote command exceeded {}s: {remote_cmd}",
                cap.as_secs()
            ))),
            Err(CappedExit::Io(e)) => Err(IsoError::unavailable(format!("spawn ssh: {e}"))),
        }
    }

    /// Whether the guest ran a command to completion in `run_dir`.
    pub async fn marker_present(&self, marker: &str) -> bool {
        let out = self.raw(&format!("test -f {}", shell_quote(marker))).await;
        matches!(out, Ok(out) if out.status == 0)
    }

    /// The remote command for an interactive-shaped exec: a session leader
    /// whose process-group id is written to `pgid_file` before the workload
    /// starts, so a later cancel can reach the whole guest tree.
    ///
    /// `mkdir`, `cd` and `setsid` are all required. `mkdir` makes a run
    /// directory self-provisioning. Without `setsid` the recorded group id is
    /// ssh's own login shell and cancel misses the workload. Without `cd` the
    /// workload would run in the guest's home rather than its lane. The
    /// workload's exit status is preserved as `ssh`'s own exit status and also
    /// written to `exit_file`, so a dropped transport is distinguishable from
    /// a workload that exited 255.
    pub fn exec_script(
        &self,
        cwd: &str,
        argv: &[String],
        pgid_file: &str,
        exit_file: &str,
    ) -> String {
        let joined = argv
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "mkdir -p {dir} && cd {dir} && exec setsid sh -c {body}",
            dir = shell_quote(cwd),
            body = shell_quote(&format!(
                "echo $$ > {}; {joined}; __frank_rc=$?; printf '%s' \"$__frank_rc\" > {}; exit $__frank_rc",
                shell_quote(pgid_file),
                shell_quote(exit_file),
            )),
        )
    }

    /// Remote command that kills a whole guest process group, TERM then KILL,
    /// tolerating an already-dead group. Exits 0 only when the group is gone,
    /// so a kill that never landed is not reported as success.
    pub fn cancel_script(pgid: Pgid) -> String {
        let pgid = pgid.get();
        format!(
            "kill -TERM -- -{pgid} 2>/dev/null; sleep 1; kill -KILL -- -{pgid} 2>/dev/null; sleep 1; if kill -0 -- -{pgid} 2>/dev/null; then exit 1; else exit 0; fi"
        )
    }

    /// Spawn a workload on the guest and hand back a handle with the same
    /// select/reap shape as a local child.
    ///
    /// The local `ssh` process is the child being awaited, so a caller's
    /// timeout and cancel arms keep working unchanged. [`RemoteChild::cancel`]
    /// additionally kills the guest's process group, which a signal to the
    /// local `ssh` pid cannot reach.
    pub fn spawn_workload(
        &self,
        cwd: &str,
        argv: &[String],
        pgid_file: &str,
        exit_file: &str,
    ) -> IsoResult<RemoteChild> {
        if argv.is_empty() || argv[0].is_empty() {
            return Err(IsoError::other("argv must be non-empty"));
        }
        let mut args = self.base_args();
        args.push(self.exec_script(cwd, argv, pgid_file, exit_file).into());
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            // The local ssh gets its own process group, so a local killpg
            // reaches this side of the transport too.
            cmd.process_group(0);
        }
        let child = cmd
            .spawn()
            .map_err(|e| IsoError::unavailable(format!("spawn ssh: {e}")))?;
        Ok(RemoteChild {
            transport: self.clone(),
            child,
            pgid_file: pgid_file.to_string(),
            exit_file: exit_file.to_string(),
        })
    }

    /// Read a process-group id back from the guest.
    ///
    /// `Ok(None)` is a missing record: the workload never started. A transport
    /// failure is `Err`, so a cancel can tell "nothing to kill" from "the kill
    /// never reached the guest".
    pub async fn read_pgid_result(&self, pgid_file: &str) -> IsoResult<Option<i32>> {
        let out = self
            .raw(&format!("cat {} 2>/dev/null", shell_quote(pgid_file)))
            .await?;
        // A missing file is cat's own non-zero status. A signalled ssh has no
        // exit code (`-1`) and must not look like a missing record: that would
        // report the cancel as success and let the caller delete the pgid file.
        if guest_pgid_read_missed(out.status, out.completed) {
            return Err(IsoError::other(format!(
                "could not read guest pgid record {pgid_file}: {}",
                first_line(&out.stderr)
            )));
        }
        if out.status != 0 {
            return Ok(None);
        }
        Ok(out.stdout.trim().parse().ok())
    }

    /// Read a process-group id back from the guest.
    pub async fn read_pgid(&self, pgid_file: &str) -> Option<i32> {
        self.read_pgid_result(pgid_file).await.ok().flatten()
    }

    /// Synchronous reachability check for [`IsolationBackend::probe`], which is
    /// a sync trait method.
    ///
    /// Blocking here rather than driving a nested runtime is deliberate:
    /// `probe` is called from `resolve()`, which runs on the blocking lane-start
    /// path, where starting a runtime would panic. The child is polled and
    /// killed on expiry, so the caller is bounded by `probe_budget` whatever
    /// `ssh` does.
    pub fn reachable_blocking(&self) -> Result<(), String> {
        let mut args = self.base_args();
        args.push("true".into());
        let mut cmd = std::process::Command::new("ssh");
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("spawn ssh: {e}"))?;
        let budget = probe_budget(self.cfg.connect_timeout, self.cfg.probe_grace);
        let deadline = std::time::Instant::now() + budget;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return match status.code() {
                        Some(0) => Ok(()),
                        code => {
                            let mut err = String::new();
                            if let Some(mut pipe) = child.stderr.take() {
                                use std::io::Read as _;
                                let _ = pipe.read_to_string(&mut err);
                            }
                            Err(match code {
                                Some(SSH_TRANSPORT_EXIT) => format!(
                                    "guest {} unreachable: {}",
                                    self.cfg.spec.destination(),
                                    first_line(&err)
                                ),
                                Some(other) => format!(
                                    "guest {} probe exited {other}: {}",
                                    self.cfg.spec.destination(),
                                    first_line(&err)
                                ),
                                None => format!(
                                    "guest {} probe died on a signal",
                                    self.cfg.spec.destination()
                                ),
                            })
                        }
                    };
                }
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "guest {} timed out after {}s",
                            self.cfg.spec.destination(),
                            budget.as_secs()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(format!("wait on ssh: {e}")),
            }
        }
    }
}

/// A workload running on the guest, driven through one local `ssh` process.
///
/// Owns both ends of the cancel problem: the local `ssh` pid, killable like a
/// local child, and the guest process-group id, killable only by a second
/// `ssh` delivering `kill -- -<pgid>`.
pub struct RemoteChild {
    transport: SshTransport,
    child: tokio::process::Child,
    pgid_file: String,
    exit_file: String,
}

impl RemoteChild {
    /// Local `ssh` pid, registered for local bookkeeping and killed when the
    /// transport itself must be torn down.
    pub fn local_pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn take_stdout(&mut self) -> Option<tokio::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<tokio::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// Await the workload. `completed` comes from the guest exit marker, never
    /// from the exit code alone, so a dropped transport cannot read as a
    /// workload that finished.
    pub async fn wait(&mut self) -> IsoResult<RemoteOutput> {
        let out = self
            .child
            .wait()
            .await
            .map_err(|e| IsoError::other(format!("wait ssh: {e}")))?;
        let status = out.code().unwrap_or(-1);
        let completed = self.transport.marker_present(&self.exit_file).await;
        Ok(RemoteOutput {
            status,
            stdout: String::new(),
            stderr: String::new(),
            completed,
        })
    }

    /// The guest process group, read back from the marker the session leader
    /// wrote. `None` when the workload never started, which needs no remote
    /// signal.
    pub async fn guest_pgid(&self) -> Option<i32> {
        self.transport.read_pgid(&self.pgid_file).await
    }

    /// Kill both ends of the workload. The local group is killed synchronously,
    /// and the guest group is signalled on a spawned task, so local teardown
    /// does not wait on the guest. Awaiting the returned future waits for that
    /// task; dropping it detaches the task.
    pub async fn cancel(&self) -> IsoResult<()> {
        #[cfg(unix)]
        if let Some(group) = self.local_pid().and_then(Pgid::new) {
            kill_group(group);
        }
        let transport = self.transport.clone();
        let pgid_file = self.pgid_file.clone();
        tokio::spawn(async move { guest_cancel_remote(&transport, &pgid_file).await })
            .await
            .map_err(|e| IsoError::other(format!("cancel task failed: {e}")))?
    }
}

/// Hard local ceiling for a reachability probe: the connect timeout plus a
/// grace for the handshake and the remote `true` to come back.
pub fn probe_budget(connect_timeout: Duration, grace: Duration) -> Duration {
    connect_timeout + grace
}

fn first_line(s: &str) -> String {
    let line = s
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.is_empty() {
        "no stderr".to_string()
    } else {
        line.to_string()
    }
}

enum CappedExit {
    TimedOut,
    Io(std::io::Error),
}

struct Output {
    status: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Spawn `ssh` and enforce `cap` locally.
///
/// There is no `timeout(1)` to lean on, so the cap is enforced in-process: the
/// child is killed on expiry and the caller gets a typed timeout rather than a
/// hung await. A child killed this way never reports success.
async fn run_ssh_capped(args: &[OsString], cap: Duration) -> Result<Output, CappedExit> {
    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(CappedExit::Io)?;
    let out = match tokio::time::timeout(cap, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => return Err(CappedExit::Io(e)),
        Err(_) => return Err(CappedExit::TimedOut),
    };
    Ok(Output {
        status: out.status.code().unwrap_or(-1),
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

/// Backend that materialises a lane on the guest and fetches its result back.
///
/// `merged` stays a local directory. [`Diff`] compares it against `lower`, the
/// ownership guards stat it, and a reviewer reads it from disk. A remote
/// `merged` would make each of those a network operation and leave a retained
/// lane unreadable. So the remote lane directory is the workload's environment,
/// and `merged` is the local materialisation of its result: `start` seeds the
/// guest from `lower`, and `diff` pulls the guest's state into `merged` before
/// the shared diff runs.
pub struct SshBackend {
    /// The guest config is fallible: an unset host, base or key is reported as
    /// `Unavailable` by `probe` and `start`, not by `new`. The message is kept
    /// as text because `IsoError` is not `Clone`.
    transport: Result<SshTransport, String>,
}

impl SshBackend {
    pub fn new(settings: &IsolationSettings) -> Self {
        let transport = SshConfig::from_settings(settings)
            .map(SshTransport::new)
            .map_err(|e| e.message().to_string());
        Self { transport }
    }

    pub fn transport(&self) -> IsoResult<&SshTransport> {
        self.transport
            .as_ref()
            .map_err(|msg| IsoError::unavailable(msg.clone()))
    }

    pub fn config(&self) -> IsoResult<&SshConfig> {
        self.transport().map(SshTransport::config)
    }

    /// Remote lane directory for a local `merged` path. The lane id is
    /// `merged`'s final component, so a lane and its guest directory share one
    /// name and a retry maps to the same place.
    pub fn lane_dir(&self, merged: &Path) -> IsoResult<String> {
        let lane = merged.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
            IsoError::other(format!("merged {} has no lane name", merged.display()))
        })?;
        self.config()?.lane_path(lane)
    }
}

impl IsolationBackend for SshBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Ssh
    }

    /// Available only when `ssh` is installed, the key is readable, and the
    /// guest answers. Any failure is `unavailable` with its reason, so
    /// [`resolve`](super::resolve) can skip this backend.
    ///
    /// The reachability leg is NOT cached: a guest that boots between two
    /// resolutions is picked up immediately, and a cached `available` would let
    /// a caller start work against a guest that has since gone away.
    fn probe(&self) -> ProbeResult {
        let transport = match self.transport() {
            Ok(transport) => transport,
            Err(e) => return ProbeResult::unavailable(e.message()),
        };
        let cfg = transport.config();
        if which("ssh").is_none() {
            return ProbeResult::unavailable("`ssh` not found on PATH");
        }
        if std::fs::metadata(&cfg.key)
            .map(|m| !m.is_file())
            .unwrap_or(true)
        {
            return ProbeResult::unavailable(format!(
                "ssh key not readable: {}",
                cfg.key.display()
            ));
        }
        match transport.reachable_blocking() {
            Ok(()) => ProbeResult::available(),
            Err(reason) => ProbeResult::unavailable(reason),
        }
    }

    /// Seed the guest lane from `lower` and materialise the local mirror.
    ///
    /// Leaves `merged` as a local directory holding the lane's content. `Diff`,
    /// the ownership guards and the human reviewer all read it. From this moment
    /// the guest is the source of truth, and `merged` is only this host's copy
    /// of it.
    ///
    /// An unreachable guest is [`IsoError::Unavailable`], never a local run. A
    /// caller that sees it falls back through [`resolve`](super::resolve)
    /// rather than executing here.
    fn start(&self, lower: &Path, merged: &Path) -> IsoResult<()> {
        let probe = self.probe();
        if !probe.available {
            return Err(IsoError::unavailable(
                probe
                    .reason
                    .unwrap_or_else(|| "guest unavailable".to_string()),
            ));
        }
        let transport = self.transport()?.clone();
        let lower = lower
            .canonicalize()
            .map_err(|e| IsoError::other(format!("isolation source {}: {e}", lower.display())))?;
        let remote_dir = self.lane_dir(merged)?;
        let merged = merged.to_path_buf();
        block_on_transport(async move {
            ownership::claim(&transport, &remote_dir).await?;
            ssh_sync::push(&transport, &lower, &remote_dir).await?;
            ssh_sync::pull(&transport, &remote_dir, &merged).await?;
            Ok(())
        })
    }

    /// Remove the guest lane behind the remote ownership guard, leaving the
    /// local mirror alone.
    ///
    /// Deleting `merged` is the caller's job. A backend that also removed the
    /// local tree would delete state it does not own.
    ///
    /// A guest that has gone away returns `Unavailable` rather than succeeding
    /// quietly. Reporting a clean teardown of a directory that is still there
    /// would be the dishonest outcome.
    fn stop(&self, merged: &Path) -> IsoResult<()> {
        let remote_dir = self.lane_dir(merged)?;
        let transport = self.transport()?.clone();
        block_on_transport(async move { ownership::remove(&transport, &remote_dir).await })
    }

    /// Override the default: fetch the guest's state into the local mirror
    /// first, then diff.
    ///
    /// The default would diff `lower` against a `merged` that only holds what
    /// `start` seeded, so every guest-side edit would be invisible.
    fn diff<'a>(&'a self, lower: &'a Path, merged: &'a Path) -> IsoFuture<'a, IsoResult<Diff>> {
        Box::pin(async move {
            let remote_dir = self.lane_dir(merged)?;
            ssh_sync::pull(self.transport()?, &remote_dir, merged).await?;
            let mut diff = default_diff(lower, merged).await?;
            // The pull leaves excluded names out of the mirror; `lower` still holds them, so they
            // would be reported as removed.
            diff.files.retain(|file| !is_excluded_path(&file.path));
            Ok(diff)
        })
    }
}

/// True when any component of `path` is an excluded name. The pull's tar and rsync excludes match at every depth, so this does too.
fn is_excluded_path(path: &Path) -> bool {
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .is_some_and(|name| ssh_sync::EXCLUDES.contains(&name))
    })
}

/// Drive a blocking trait method's async work.
///
/// `start` and `stop` are synchronous on the trait, while this backend talks
/// over a socket. The runtime is built on a dedicated thread, so this works
/// whether or not the caller is already inside a Tokio runtime. Building one in
/// place would panic inside a runtime.
fn block_on_transport<F>(work: F) -> IsoResult<()>
where
    F: Future<Output = IsoResult<()>> + Send,
{
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| IsoError::other(format!("build transport runtime: {e}")))?;
            runtime.block_on(work)
        });
        handle
            .join()
            .unwrap_or_else(|_| Err(IsoError::other("transport thread panicked")))
    })
}

/// `command -v` equivalent: an executable file on `PATH`.
fn which(bin: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(bin))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Settle a guest cancel from what the transport actually did.
///
/// `read_failed` means the pgid record could not be read, so the kill never
/// ran. `kill_status` is the cancel script's exit when a record existed;
/// `None` means that command never returned. Status 0 is the only success:
/// the group is gone. Any other outcome is a failure, and the caller must
/// keep the pgid record so a later cancel or a leak check can still find it.
/// A pgid read that did not reach the guest. Status `-1` is a signalled
/// local `ssh` (no exit code); `255` is OpenSSH's transport failure. Neither
/// is cat reporting a missing file.
pub fn guest_pgid_read_missed(status: i32, completed: bool) -> bool {
    !completed || status < 0 || status == SSH_TRANSPORT_EXIT
}

pub fn guest_cancel_settled(
    read_failed: bool,
    pgid: Option<i32>,
    kill_status: Option<i32>,
) -> Result<(), &'static str> {
    if read_failed {
        return Err("guest cancel could not read the pgid record");
    }
    match (pgid, kill_status) {
        (None, _) => Ok(()),
        (Some(_), Some(0)) => Ok(()),
        (Some(_), _) => Err("guest cancel did not kill the process group"),
    }
}

async fn guest_cancel_remote(transport: &SshTransport, pgid_file: &str) -> IsoResult<()> {
    let pgid = match transport.read_pgid_result(pgid_file).await {
        Err(error) => {
            return guest_cancel_settled(true, None, None)
                .map_err(|reason| IsoError::other(format!("{reason}: {error}")));
        }
        Ok(pgid) => pgid,
    };
    let Some(pgid) = pgid
        .and_then(|pid| u32::try_from(pid).ok())
        .and_then(Pgid::new)
    else {
        return guest_cancel_settled(false, None, None).map_err(IsoError::other);
    };
    let out = match transport.raw(&SshTransport::cancel_script(pgid)).await {
        Err(error) => {
            return guest_cancel_settled(false, Some(pgid.get()), None)
                .map_err(|reason| IsoError::other(format!("{reason}: {error}")));
        }
        Ok(out) => out,
    };
    guest_cancel_settled(false, Some(pgid.get()), Some(out.status)).map_err(IsoError::other)
}

