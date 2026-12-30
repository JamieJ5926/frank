//! A read-only lane turn run as a `frank -p` child process, the `lanes.workerProcess` pilot. The
//! child gets the lane's task on stdin and prints each agent event as a JSON line, which feeds the
//! same [`Accum`] the in-process turn fills.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};
use frank_proc::process_groups::{GroupGuard, Pgid, kill_group, new_session};
use frank_rpc::client::decode_event;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio_util::sync::CancellationToken;

use super::runtime::Accum;
use frank_tools_lanes::tools::task::budget;

/// The stderr bytes a failed child's error text keeps: the last ones, where its failure is said.
const STDERR_TAIL_BYTES: usize = 2000;

/// Runs `task` as a read-only `frank -p` child in `cwd` and feeds its events into `accum`. A
/// non-zero exit or a signal death is an error whose text is the child's stderr tail. A cancel
/// kills the child's process group and returns `Ok`; the caller settles a cancelled lane as
/// cancelled.
pub(super) struct Turn<'a> {
    /// The approval mode the lane row carries; pushed as `--approval-mode <name>` when set.
    pub approval_mode: Option<frank_types::ApprovalMode>,
    pub approvals: Option<(&'a frank_lanes::children::ApprovalTarget, &'a str)>,
    pub cwd: &'a Path,
    /// The daemon's sessions root, passed as `--session-dir`.
    pub session_dir: &'a Path,
    pub model: Option<&'a str>,
    pub task: &'a str,
    pub context: Option<&'a str>,
    pub max_wall: Option<Duration>,
    /// The lane's shell policy, applied to the child as it is to the lane's bash commands: its env
    /// (the lane gitconfig, scratch dir, daemon socket, frank on PATH) and the names it unsets.
    pub shell: &'a frank_tools::bash::ShellPolicy,
}

pub(super) async fn run(
    turn: Turn<'_>,
    cancel: &CancellationToken,
    accum: &mut Accum,
    on_event: &dyn Fn(),
) -> anyhow::Result<Option<String>> {
    let Turn {
        approval_mode,
        approvals,
        cwd,
        session_dir,
        model,
        task,
        context,
        max_wall,
        shell,
    } = turn;
    // tokio clamps a sleep that is too far off to the clock's range, so a huge wall never panics. No
    // wall cap sleeps for `Duration::MAX`, which the clock cannot reach.
    let wall = tokio::time::sleep(max_wall.unwrap_or(Duration::MAX));
    tokio::pin!(wall);
    let frank = frank_binary()?;
    let mut command = Command::new(&frank);
    // No `--no-session`: the child's calls are indexed only from a session file on disk (the index
    // sink is set up for sessions only), and the day's spend that `lanes.dailyMaxUsd` reads is
    // measured from that index, so an in-memory child's spend would never reach the ceiling.
    command.args(["-p", "--mode", "json", "--allow", "read-only"]);
    // The daemon's session root, not the child's project settings: a read-only lane runs in a source
    // checkout, whose `sessionDir` the child would otherwise resolve against the checkout.
    command.arg("--session-dir").arg(session_dir);
    if let Some(model) = model {
        command.args(["--model", model]);
    }
    if let Some(mode) = approval_mode {
        command.args(["--approval-mode", mode.as_str()]);
    }
    if let Some(approvals) = approvals {
        command.arg("--worker-approvals").arg(serde_json::to_string(&approvals)?);
    }
    // The job context is the `context` a `task` call shared with its items. The child has no lane
    // brief section, so it leads the task text on stdin.
    let text = match context {
        Some(context) => format!("## Context\n{context}\n\n{task}"),
        None => task.to_owned(),
    };
    command.current_dir(cwd);
    // The lane's shell environment, as its bash commands get it; the policy's unset names (the
    // agent dir variable among them) are removed so the child's shells carry none.
    for name in &shell.unset {
        command.env_remove(name);
    }
    for (key, value) in &shell.env {
        command.env(key, value);
    }
    let mut command = new_session(command, 0, 0)
        .with_context(|| format!("starting {}", frank.display()))?;
    // A lane future dropped before its cancel fires must not leave the child running.
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .with_context(|| format!("starting {}", frank.display()))?;
    let pid = child.id().context("the child has no process id")?;
    // Tracked under the lane's owner, so a forced exit kills the child's group as it kills a bash
    // command's.
    let _group = Pgid::new(pid).map(GroupGuard::track);
    let mut stdin = child.stdin.take().context("the child has no stdin")?;
    let mut stdout =
        BufReader::new(child.stdout.take().context("the child has no stdout")?).lines();
    let mut stderr = child.stderr.take().context("the child has no stderr")?;
    let mut unknown_logged = false;
    let pump = async {
        // A child that exits before it reads its stdin is reported by its exit status below.
        let _ = stdin.write_all(text.as_bytes()).await;
        drop(stdin);
        let read_events = async {
            while let Some(line) = stdout.next_line().await? {
                if let Ok(Some(event)) = decode_event(&line, &mut unknown_logged) {
                    on_event();
                    accum.observe(&event);
                }
            }
            Ok::<(), std::io::Error>(())
        };
        let read_stderr = async {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await?;
            Ok::<Vec<u8>, std::io::Error>(bytes)
        };
        let (events, bytes) = tokio::join!(read_events, read_stderr);
        events?;
        bytes
    };
    // "wall time" is the name the in-process chat gives its wall cap in its budget message.
    // The wall cap ends the child the way the in-process wall timer ends a chat: its group is killed
    // and the lane settles with the budget message, not as a failure.
    let stderr_bytes = tokio::select! {
        () = cancel.cancelled() => return kill_and_reap(pid, &mut child).await.map(|()| None),
        () = &mut wall => {
            kill_and_reap(pid, &mut child).await?;
            return Ok(Some(budget::message_for_cap("wall time")));
        }
        bytes = pump => bytes?,
    };
    let status = tokio::select! {
        () = cancel.cancelled() => return kill_and_reap(pid, &mut child).await.map(|()| None),
        () = &mut wall => {
            kill_and_reap(pid, &mut child).await?;
            return Ok(Some(budget::message_for_cap("wall time")));
        }
        status = child.wait() => status?,
    };
    if status.success() {
        return Ok(None);
    }
    let tail = &stderr_bytes[stderr_bytes.len().saturating_sub(STDERR_TAIL_BYTES)..];
    let tail = String::from_utf8_lossy(tail).trim().to_owned();
    if tail.is_empty() {
        bail!("{} exited with {status}", frank.display());
    }
    bail!("{tail}")
}

/// Whether `path` names an executable file: a file, and on Unix with an executable bit.
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The directory holding the `frank` a lane shell should find on its `PATH`: beside the running
/// daemon when that directory holds an executable `frank`, else the same directory
/// canonicalised (a daemon started through the `.frank-install/current` link names its
/// generation), else `.frank-install/current` under the exe directory or under the
/// `update.binDir` the daemon's global settings resolve to, else that `binDir` itself when
/// it holds one, else `None`. A daemon started from a generation directory whose exe dir
/// holds `frank-daemon` but whose `frank` file sits in `.frank-install/current` or `binDir`
/// still leaves its lanes a `frank` to run, the installed one.
pub(crate) fn frank_dir(settings: &frank_settings::Settings, agent_dir: &Path) -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let bin_dir = frank_update::update::install_dirs(settings, agent_dir)
        .ok()
        .map(|dirs| dirs.bin_dir);
    let current_link = |dir: &Path| dir.join(".frank-install").join("current");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = &exe_dir {
        candidates.push(dir.clone());
        if let Ok(canonical) = std::fs::canonicalize(dir) {
            candidates.push(canonical);
        }
        candidates.push(current_link(dir));
    }
    if let Some(dir) = &bin_dir {
        candidates.push(current_link(dir));
        candidates.push(dir.clone());
    }
    candidates
        .into_iter()
        .find(|dir| is_executable_file(&dir.join(frank_update::update::FRANK_BINARY)))
}

/// Prepends the directory [`frank_dir`] names to the lane env's `PATH`, deduped against what is
/// already there. When the env carries a `PATH` it is the base; when it carries none (a lane env
/// carries none today), the base is the daemon's inherited `PATH`, so entries such as `git`,
/// `ls` and `cargo` stay reachable behind the frank dir instead of dropping to the frank dir
/// alone. When neither carries a `PATH`, sets `PATH` to the dir alone. A `None` directory
/// leaves `env` untouched.
pub(crate) fn prepend_frank_dir(env: &mut Vec<(String, String)>, dir: Option<&Path>) {
    let Some(dir) = dir else { return };
    let dir_text = dir.to_string_lossy().into_owned();
    let base = match env.iter().find(|(key, _)| key == "PATH") {
        Some((_, value)) => std::env::split_paths(value)
            .filter(|entry| entry != dir)
            .collect::<Vec<_>>(),
        None => match std::env::var_os("PATH") {
            Some(process_path) => std::env::split_paths(&process_path)
                .filter(|entry| entry != dir)
                .collect::<Vec<_>>(),
            None => Vec::new(),
        },
    };
    let mut dirs = vec![dir.to_path_buf()];
    dirs.extend(base);
    let joined = std::env::join_paths(dirs).map_or_else(
        |_| dir_text.clone(),
        |paths| paths.to_string_lossy().into_owned(),
    );
    match env.iter_mut().find(|(key, _)| key == "PATH") {
        Some((_, value)) => *value = joined,
        None => env.push(("PATH".to_owned(), joined)),
    }
}

/// The `frank` binary beside the running daemon. The daemon ships as `frank-daemon` in the same
/// directory, so there is no PATH lookup.
pub(crate) fn frank_binary() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("the daemon binary has no directory")?;
    let frank = dir.join(frank_update::update::FRANK_BINARY);
    if !frank.is_file() {
        bail!(
            "the worker process binary {} does not exist",
            frank.display()
        );
    }
    Ok(frank)
}

/// Kills the child's process group, which the child leads, and reaps the child.
async fn kill_and_reap(pid: u32, child: &mut Child) -> anyhow::Result<()> {
    if let Some(group) = Pgid::new(pid) {
        kill_group(group);
    }
    child.wait().await?;
    Ok(())
}
