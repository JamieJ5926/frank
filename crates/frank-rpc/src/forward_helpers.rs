use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{ForwardError, ForwardPolicy, ForwardSpec, HelloProbe, SpecError};
use crate::lane_client::{Connector, answers_within};

pub(super) fn validate(name: &str, ssh: &str, remote_socket: &Path) -> Result<(), SpecError> {
    let name_ok = !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !name_ok {
        return Err(SpecError::Name(name.to_string()));
    }
    if ssh.is_empty() || ssh.starts_with('-') {
        return Err(SpecError::Ssh(ssh.to_string()));
    }
    if !remote_socket.is_absolute() {
        return Err(SpecError::RemoteSocket(remote_socket.to_path_buf()));
    }
    Ok(())
}

/// Probes the forward's socket every `hello.interval` until `hello.failures` probes in a row go
/// unanswered. Returns when the link is wedged, with the span from its first answered probe to its
/// last one (how long it answered hellos), or `None` if no probe ever answered.
pub(super) async fn watch_hello(connector: Connector, hello: HelloProbe) -> Option<Duration> {
    let mut answered: Option<(Instant, Instant)> = None;
    let mut misses = 0;
    loop {
        tokio::time::sleep(hello.interval).await;
        if answers_within(&connector, hello.timeout, hello.reply_max_bytes).await {
            let now = Instant::now();
            answered = Some(answered.map_or((now, now), |(first, _)| (first, now)));
            misses = 0;
        } else {
            misses += 1;
            if misses >= hello.failures {
                return answered.map(|(first, last)| last - first);
            }
        }
    }
}

/// The peers directory, owner-only, so a forward socket ssh creates with the umask's mode is not
/// reachable by another user.
pub(super) fn prepare_socket_dir(socket: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match socket.parent() {
        Some(dir) => std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir),
        None => Ok(()),
    }
}

pub(super) fn socket_exists(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

/// Owner-only, for the hashed fallback path that lives in the shared temp directory. A failure is
/// returned, because a socket another local user can still reach is not one to listen on.
pub(super) fn restrict_socket(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// Unlink a socket file. A missing file is the goal state, so `NotFound` is `Ok`; every other
/// failure is returned, because the file is still there and the caller must say so.
pub(super) fn remove_socket(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// How the one-shot ssh that clears a stale relay socket ended.
pub(super) enum Cleared {
    Done,
    Cancelled,
    Failed(ForwardError),
}

/// Run `command` on the peer over one ssh bounded by `policy.up_timeout` and `cancel`, to remove a
/// stale relay socket before the relay forward starts.
pub(super) async fn clear_remote_socket(
    spec: &ForwardSpec,
    policy: &ForwardPolicy,
    command: &str,
    cancel: &CancellationToken,
) -> Cleared {
    let mut child = match Command::new("/bin/sh")
        .arg("-c")
        .arg(super::LEASE)
        .arg("frank-tunnel")
        .arg(&policy.ssh_binary)
        .args(policy.ssh_options())
        .arg("--")
        .arg(&spec.ssh)
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Cleared::Failed(ForwardError::SshMissing);
        }
        Err(error) => {
            return Cleared::Failed(ForwardError::ForwardFailed(format!(
                "spawn {}: {error}",
                policy.ssh_binary
            )));
        }
    };
    // This write end is the lease: dropping it kills the tunnel.
    let _lease = child.stdin.take();
    let tail = child
        .stderr
        .take()
        .map(|stderr| tokio::spawn(read_tail(stderr, policy.stderr_tail_bytes)));
    let waited = tokio::select! {
        () = cancel.cancelled() => {
            crate::forward_reap::kill_and_wait(&mut child).await;
            return Cleared::Cancelled;
        }
        waited = tokio::time::timeout(policy.up_timeout, child.wait()) => waited,
    };
    let code = match waited {
        Ok(waited) => waited.ok().and_then(|status| status.code()),
        Err(_) => {
            crate::forward_reap::kill_and_wait(&mut child).await;
            return Cleared::Failed(ForwardError::ForwardFailed(format!(
                "clearing stale relay socket {} timed out",
                spec.remote_socket().display()
            )));
        }
    };
    let stderr = match tail {
        Some(handle) => handle.await.unwrap_or_default(),
        None => String::new(),
    };
    match code {
        Some(0) => Cleared::Done,
        _ => Cleared::Failed(ForwardError::from_exit(code, &stderr)),
    }
}

/// The last `limit` bytes of `reader`, lossily decoded, read until EOF.
pub(super) async fn read_tail<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> String {
    let mut kept: Vec<u8> = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > limit {
                    kept.drain(..kept.len() - limit);
                }
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}
