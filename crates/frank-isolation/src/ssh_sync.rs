//! Moving a tree between this host and a guest, over the existing SSH
//! transport.
//!
//! Two methods, chosen automatically: `rsync` over the multiplexed SSH
//! connection when the guest has `rsync`, and a `tar` stream over the same
//! connection when it does not. The tar path is not a fallback for show: a
//! stock guest may have `tar` and no `rsync`, and the backend has to work on a
//! guest nobody provisioned for it.
//!
//! Both directions are one-way and explicit. [`push`] seeds a guest lane from
//! the read-only `lower` tree; [`pull`] brings the guest's state back into the
//! local `merged` mirror. Nothing here decides *whether* to sync; the caller
//! owns that.
//!
//! Both directions MIRROR. The destination ends up equal to the source and
//! nothing else survives there. `rsync --delete` gives that for free, but tar
//! has no `--delete` and a plain `tar -x` merges, so a file removed at the
//! source would silently survive and a later `diff` would report remote state
//! that does not exist locally. That failure fakes success, the worst direction
//! to fail in, so the tar path clears the destination first.
//!
//! Clearing is only ever safe behind an ownership proof. The guest tree is
//! guarded by [`guard_owned_remote`], which requires the `start`-time marker;
//! the local mirror is guarded by [`clear_local_dir`], which refuses a relative
//! or root path. Clearing is otherwise safe because a lane is derived state:
//! `lower` is the source of truth, and `push` runs inside `start` before any
//! workload writes.
//!
//! Three names are always excluded, in both directions and under both methods:
//! the ownership marker, so cleanup stays authorised; the guest's `target/`,
//! which is build output rather than lane content; and `.git`, whose index is
//! not lane content and whose size would make every sync pay for it.

use std::path::Path;
use std::process::Stdio;

use super::ownership::{OWNERSHIP_MARKER, guard_owned_remote};
use super::ssh::{RemoteOutput, SshTransport};
use super::{IsoError, IsoResult};
use frank_proc::shell_quote;

/// Directory names never synced, in either direction.
pub const EXCLUDES: &[&str] = &[OWNERSHIP_MARKER, "target", ".git"];

/// Which mechanism carried a sync, so a caller can tell which path ran on a
/// given guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMethod {
    Rsync,
    Tar,
}

/// Copy `local`'s contents into `remote_dir` on the guest.
///
/// The guest directory must already exist and already be claimed by
/// [`ownership::claim`](super::ownership::claim). Contents, not the directory
/// itself: a trailing slash is implied, so a caller cannot nest a lane inside
/// itself.
pub async fn push(
    transport: &SshTransport,
    local: &Path,
    remote_dir: &str,
) -> IsoResult<SyncMethod> {
    push_with(transport, local, remote_dir, None).await
}

/// [`push`] with the carrier chosen by the caller instead of detected.
///
/// `Some(method)` exercises a specific carrier. Detection reads the guest, so
/// without this the tar path on a guest that HAS rsync could not be driven at
/// all: a carrier would be tested only when the environment happened to select
/// it.
pub async fn push_with(
    transport: &SshTransport,
    local: &Path,
    remote_dir: &str,
    forced: Option<SyncMethod>,
) -> IsoResult<SyncMethod> {
    if !local.is_dir() {
        return Err(IsoError::other(format!(
            "sync source {} is not a directory",
            local.display()
        )));
    }
    let method = match forced {
        Some(method) => method,
        None => detect(transport).await,
    };
    match method {
        SyncMethod::Rsync => {
            run(&rsync_push_argv(transport, local, remote_dir), "rsync push").await?;
            Ok(SyncMethod::Rsync)
        }
        SyncMethod::Tar => {
            // Ownership first, then clear. Reversing these would make the clear
            // an unguarded remote `rm -rf`.
            guard_owned_remote(transport, remote_dir).await?;
            // The marker is written only after a successful extract, never
            // before. A marked-but-partial lane would let a later `stop` remove
            // a tree that was never complete, reporting a clean teardown. With
            // marker-last, a failed push leaves an unmarked directory, which the
            // guard refuses to remove, so the failure surfaces.
            let remote = format!(
                "rm -rf {dir} && mkdir -p {dir} && {{ tar -C {dir} -xf -; s=$?; cat >/dev/null; if [ \"$s\" -ne 0 ]; then exit \"$s\"; fi; : > {marker}; }}",
                dir = shell_quote(remote_dir),
                marker = shell_quote(&format!("{remote_dir}/{OWNERSHIP_MARKER}")),
            );
            let pipeline = format!(
                "tar -C {} -cf - {} . | {} {}",
                shell_quote(&local.display().to_string()),
                excludes(),
                transport.ssh_command_string(),
                shell_quote(&remote),
            );
            run_pipeline(&pipeline, "tar push").await?;
            Ok(SyncMethod::Tar)
        }
    }
}

/// Copy the guest's `remote_dir` contents back into `local`.
pub async fn pull(
    transport: &SshTransport,
    remote_dir: &str,
    local: &Path,
) -> IsoResult<SyncMethod> {
    pull_with(transport, remote_dir, local, None).await
}

/// [`pull`] with the carrier chosen by the caller. See [`push_with`].
pub async fn pull_with(
    transport: &SshTransport,
    remote_dir: &str,
    local: &Path,
    forced: Option<SyncMethod>,
) -> IsoResult<SyncMethod> {
    std::fs::create_dir_all(local)
        .map_err(|e| IsoError::other(format!("create sync dest {}: {e}", local.display())))?;
    let method = match forced {
        Some(method) => method,
        None => detect(transport).await,
    };
    match method {
        SyncMethod::Rsync => {
            run(&rsync_pull_argv(transport, remote_dir, local), "rsync pull").await?;
            Ok(SyncMethod::Rsync)
        }
        SyncMethod::Tar => {
            clear_local_dir(local)?;
            let remote = format!("tar -C {} -cf - {} .", shell_quote(remote_dir), excludes());
            let pipeline = format!(
                "{} {} | {{ tar -C {} -xf -; s=$?; cat >/dev/null; exit \"$s\"; }}",
                transport.ssh_command_string(),
                shell_quote(&remote),
                shell_quote(&local.display().to_string()),
            );
            run_pipeline(&pipeline, "tar pull").await?;
            Ok(SyncMethod::Tar)
        }
    }
}

/// The `rsync` argv that pushes `local`'s contents into `remote_dir`.
///
/// The guest is named once, as the remote spec. `-e` carries the ssh options
/// only: rsync runs `-e` with the host from that spec appended, so a
/// destination inside `-e` would reach ssh twice and break the session.
pub fn rsync_push_argv(transport: &SshTransport, local: &Path, remote_dir: &str) -> Vec<String> {
    let mut argv = rsync_base_argv(transport);
    argv.push(format!("{}/", local.display()));
    argv.push(format!(
        "{}:{remote_dir}/",
        transport.config().spec.destination()
    ));
    argv
}

/// The `rsync` argv that pulls `remote_dir`'s contents into `local`. See
/// [`rsync_push_argv`].
pub fn rsync_pull_argv(transport: &SshTransport, remote_dir: &str, local: &Path) -> Vec<String> {
    let mut argv = rsync_base_argv(transport);
    argv.push(format!(
        "{}:{remote_dir}/",
        transport.config().spec.destination()
    ));
    argv.push(format!("{}/", local.display()));
    argv
}

/// The flags shared by both rsync directions, through the `--` that precedes
/// the two positional paths.
fn rsync_base_argv(transport: &SshTransport) -> Vec<String> {
    let mut argv = vec![
        "rsync".to_string(),
        "-az".to_string(),
        "--delete".to_string(),
    ];
    for name in EXCLUDES {
        argv.push(format!("--exclude={name}"));
    }
    argv.push("-e".to_string());
    argv.push(transport.ssh_options_string());
    // Ends rsync's options, so a local path that starts with `-` is a path.
    argv.push("--".to_string());
    argv
}

/// Empty `dir` so a tar extract lands in a mirror rather than a merge.
///
/// `Ok` when `dir` does not exist: nothing to clear is the same outcome as
/// clearing nothing. Refuses a relative path, the filesystem root, and a
/// symlink, because this deletes whatever it is pointed at.
pub fn clear_local_dir(dir: &Path) -> IsoResult<()> {
    if !dir.is_absolute() {
        return Err(IsoError::other(format!(
            "refusing to clear relative path {}",
            dir.display()
        )));
    }
    if dir.parent().is_none() {
        return Err(IsoError::other(format!(
            "refusing to clear filesystem root {}",
            dir.display()
        )));
    }
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(IsoError::other(format!("stat {}: {e}", dir.display()))),
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(IsoError::other(format!(
                "refusing to clear symlink {}",
                dir.display()
            )));
        }
        Ok(_) => {}
    }
    let entries = std::fs::read_dir(dir)
        .map_err(|e| IsoError::other(format!("read_dir {}: {e}", dir.display())))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| IsoError::other(format!("read_dir {}: {e}", dir.display())))?;
        let path = entry.path();
        // The marker stays: the local mirror's removal is gated on it.
        if entry.file_name().to_str() == Some(OWNERSHIP_MARKER) {
            continue;
        }
        // symlink_metadata, not is_dir: `is_dir` follows a link, and a function
        // whose whole job is deleting should say what it deletes. A link is
        // unlinked; a real directory is removed recursively.
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| IsoError::other(format!("stat {}: {e}", path.display())))?;
        let removed = if meta.file_type().is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        removed.map_err(|e| IsoError::other(format!("clear {}: {e}", path.display())))?;
    }
    Ok(())
}

/// `tar --exclude=` flags for [`EXCLUDES`].
fn excludes() -> String {
    EXCLUDES
        .iter()
        .map(|name| format!("--exclude={name}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run one local program to completion. No shell: argv is passed directly, so
/// a path with spaces needs no quoting and cannot be reinterpreted.
async fn run(argv: &[String], what: &str) -> IsoResult<()> {
    let (program, rest) = argv
        .split_first()
        .ok_or_else(|| IsoError::other("empty argv"))?;
    let out = tokio::process::Command::new(program)
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                IsoError::unavailable(format!("{what}: `{program}` not on PATH"))
            }
            _ => IsoError::other(format!("{what}: spawn {program}: {e}")),
        })?;
    if out.status.success() {
        return Ok(());
    }
    Err(IsoError::other(format!(
        "{what} exited {}: {}",
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// Run a two-sided pipeline through `sh`, because this sync crosses a process
/// boundary in each direction.
///
/// A pipeline's exit status is its LAST command's, which on the pull path is
/// the local `tar` rather than the remote side. `set -o pipefail` makes ssh's
/// own non-zero status propagate, so both directions fail loudly.
async fn run_pipeline(pipeline: &str, what: &str) -> IsoResult<()> {
    let out = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(format!("set -o pipefail; {pipeline}"))
        // macOS bsdtar writes an AppleDouble `._name` companion for every file
        // with extended attributes or a resource fork. Without this the guest
        // receives those companions as real files and every later diff reports
        // them as Added. GNU tar on the guest does not do this, so only the
        // host side needs it.
        .env("COPYFILE_DISABLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| IsoError::other(format!("{what}: spawn sh: {e}")))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    // ssh's own failure code above 128, or a dropped transport, means the guest
    // is the problem rather than the local side.
    let status = out.status.code().unwrap_or(-1);
    let message = stderr.trim();
    if status >= 128 || message.contains("Connection") || message.contains("ssh:") {
        return Err(IsoError::unavailable(format!("{what}: {message}")));
    }
    Err(IsoError::other(format!(
        "{what} exited {status}: {message}"
    )))
}

/// Turn a remote command's output into `Ok`, or an error that says whether the
/// transport or the command failed.
pub fn expect_ok(out: RemoteOutput, what: &str) -> IsoResult<()> {
    if out.success() {
        return Ok(());
    }
    if !out.completed {
        return Err(IsoError::unavailable(format!(
            "{what}: transport dropped ({})",
            out.stderr.trim()
        )));
    }
    Err(IsoError::other(format!(
        "{what} exited {}: {}",
        out.status,
        out.stderr.trim()
    )))
}

/// Pick the sync mechanism for this guest: `rsync` when it is installed there,
/// `tar` otherwise.
///
/// Decided per sync rather than cached process-wide, so a guest provisioned
/// between two syncs starts using `rsync` with no restart.
async fn detect(transport: &SshTransport) -> SyncMethod {
    match transport.raw("command -v rsync >/dev/null 2>&1").await {
        Ok(out) if out.status == 0 => SyncMethod::Rsync,
        _ => SyncMethod::Tar,
    }
}
