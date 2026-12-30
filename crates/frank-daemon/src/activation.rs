//! Activation: pending, ready, draining, failed and stopped, published in the bind-then-publish
//! order.
//!
//! The daemon writes a pending record, binds its socket, then publishes ready, and a spawner that
//! cannot reach the socket reads the record to say why. The record is the activation state; the
//! daemon holds no second copy of it.
//!
//! The record type and its reader live in `frank_rpc::daemon`, because the spawner reads them too.
//!
//! Source: old Frank `crates/frank_daemon/src/activation.rs` (82 lines) and
//! `activation_server.rs` (356) for the pending/ready/failed states and the bind-then-publish
//! order. The build-record staging is dropped: `frank build request` owns build records, and
//! `activation.json` carries the build sha the socket serves.

use std::io;
use std::sync::OnceLock;

use frank_fs::ordered_writer::OrderedWriter;
use frank_rpc::daemon::{ActivationRecord, DaemonPaths, StateWord, read_record};

/// `None` when the writer thread could not start.
fn writer() -> Option<&'static OrderedWriter> {
    static WRITER: OnceLock<Option<OrderedWriter>> = OnceLock::new();
    WRITER
        .get_or_init(|| {
            OrderedWriter::start("frank-activation-writer")
                .inspect_err(|error| {
                    eprintln!("frank-daemon: cannot start the activation writer thread: {error}");
                })
                .ok()
        })
        .as_ref()
}

/// Publishes one daemon run's activation record.
pub struct Activation {
    paths: DaemonPaths,
    pid: u32,
    build: String,
}

impl Activation {
    pub fn new(paths: DaemonPaths, build: &str) -> Self {
        Self {
            paths,
            pid: std::process::id(),
            build: build.to_string(),
        }
    }

    /// Write the pending record, before the bind.
    pub fn mark_pending(&self) -> io::Result<()> {
        self.publish(StateWord::Pending, None, None, None, None)
    }

    /// Write the pending record of an exec'd image: the Unix milliseconds by which it must reach
    /// ready, and the version line of the build it execs.
    pub fn mark_reloading(&self, ready_by_ms: u64, reload_build: &str) {
        if let Err(error) = self.publish(
            StateWord::Pending,
            None,
            Some(ready_by_ms),
            Some(reload_build.to_string()),
            Some(self.build.clone()),
        ) {
            eprintln!("frank-daemon: activation record not published (pending): {error}");
        }
    }

    /// Publish ready, after the bind succeeded. The socket the daemon bound is in the record, so
    /// a spawner reads it rather than guessing.
    pub fn mark_ready(&self) -> io::Result<()> {
        self.publish(StateWord::Ready, None, None, None, None)
    }

    /// Publish draining when a stop starts finishing the running work.
    pub fn mark_draining(&self) {
        if let Err(error) = self.publish(StateWord::Draining, None, None, None, None) {
            eprintln!("frank-daemon: activation record not published (draining): {error}");
        }
    }

    /// Publish a failure with its message. The daemon exits after this.
    pub fn mark_failed(&self, message: &str) {
        if let Err(error) =
            self.publish(StateWord::Failed, Some(message.to_string()), None, None, None)
        {
            eprintln!("frank-daemon: activation record not published (failed): {error}");
        }
    }

    /// The record, when it shows a daemon that never recorded how it ended. Every way the daemon
    /// leaves that it can log ends in `stopped` or `failed`, except an exec, which leaves `pending`
    /// for its own new image (same pid); a record still `pending`, `ready` or `draining` from another
    /// process was left by one that died first (SIGKILL, a host restart, a crash it could not log).
    pub fn open_record(paths: &DaemonPaths) -> Option<ActivationRecord> {
        read_record(paths).filter(|record| {
            matches!(
                record.state,
                StateWord::Pending | StateWord::Ready | StateWord::Draining
            )
        })
    }

    /// Publish `failed` over a record this process left open, as a panic or an error return does
    /// before the process leaves. A record another process wrote, or one already `stopped` or
    /// `failed`, is not touched, so a start that lost the lock race never marks the winner failed.
    pub fn close_if_open(paths: &DaemonPaths, message: &str) {
        if let Some(writer) = writer() {
            writer.flush();
        }
        frank_rpc::daemon::with_record_lock(|| {
            if let Some(record) = Self::open_record(paths)
                && record.pid == std::process::id()
                && let Err(error) = Self::new(paths.clone(), &record.build).publish_locked(
                    StateWord::Failed,
                    Some(message.to_string()),
                    None,
                    None,
                    None,
                )
            {
                eprintln!("frank-daemon: activation record not published (failed): {error}");
            }
        });
    }

    /// Publish the stopped record on a graceful exit.
    pub fn mark_stopped(&self) {
        if let Err(error) = self.publish(StateWord::Stopped, None, None, None, None) {
            eprintln!("frank-daemon: activation record not published (stopped): {error}");
        }
    }

    /// Publish `state` with no message, for a handover that names its own state.
    pub fn mark(&self, state: StateWord) {
        if let Err(error) = self.publish(state, None, None, None, None) {
            eprintln!("frank-daemon: activation record not published ({state:?}): {error}");
        }
    }

    /// Re-publish this process's open record unchanged, so its heartbeat stamp moves forward. A
    /// record another pid wrote, or one already `stopped` or `failed`, is left alone.
    pub fn heartbeat(&self) {
        let paths = self.paths.clone();
        let pid = self.pid;
        let build = self.build.clone();
        let Some(writer) = writer() else {
            eprintln!("frank-daemon: activation heartbeat not published: writer thread is gone");
            return;
        };
        if writer
            .submit(move || {
                let this = Activation { paths, pid, build };
                // The read and the pid check sit under the record lock with the publish, so a
                // failure that lands between them cannot be re-published as the state this read
                // saw.
                frank_rpc::daemon::with_record_lock(|| {
                    let Some(record) = Self::open_record(&this.paths) else {
                        return;
                    };
                    if record.pid != this.pid {
                        return;
                    }
                    if let Err(error) = this.publish_locked(
                        record.state,
                        record.message,
                        record.ready_by_ms,
                        record.reload_build,
                        record.replaced_build,
                    ) {
                        eprintln!(
                            "frank-daemon: activation record not published ({:?}): {error}",
                            record.state
                        );
                    }
                });
            })
            .is_err()
        {
            eprintln!("frank-daemon: activation heartbeat not published: writer thread is gone");
        }
    }

    /// Publish `state`, under the record lock: a reload deadline in this process may be restoring
    /// the previous build and exiting, and a Ready must not land inside that.
    fn publish(
        &self,
        state: StateWord,
        message: Option<String>,
        ready_by_ms: Option<u64>,
        reload_build: Option<String>,
        replaced_build: Option<String>,
    ) -> io::Result<()> {
        let paths = self.paths.clone();
        let pid = self.pid;
        let build = self.build.clone();
        writer()
            .and_then(|writer| {
                writer.submit_and_wait(move || {
                    let this = Activation { paths, pid, build };
                    frank_rpc::daemon::with_record_lock(|| {
                        this.publish_locked(state, message, ready_by_ms, reload_build, replaced_build)
                    })
                })
            })
            .ok_or_else(|| io::Error::other("activation writer thread is gone"))?
    }

    /// Publish `state`. The reload deadline and the builds it names carry forward from the record on
    /// disk, whichever pid wrote it, so a start that runs after a failed reload (a new pid, inside
    /// the deadline) still leaves the deadline a later rollback reads. A Ready publish carries the
    /// deadline only, which bounds a client's connect retry until the accept loop runs, and drops
    /// the recorded builds.
    fn publish_locked(
        &self,
        state: StateWord,
        message: Option<String>,
        ready_by_ms: Option<u64>,
        reload_build: Option<String>,
        replaced_build: Option<String>,
    ) -> io::Result<()> {
        let old = read_record(&self.paths);
        let ready_by_ms = ready_by_ms.or(old.as_ref().and_then(|old| old.ready_by_ms));
        let (reload_build, replaced_build) = match old.filter(|_| state != StateWord::Ready) {
            Some(old) => (
                reload_build.or(old.reload_build),
                replaced_build.or(old.replaced_build),
            ),
            None => (reload_build, replaced_build),
        };
        let heartbeat_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let record = ActivationRecord {
            state,
            pid: self.pid,
            build: self.build.clone(),
            socket: self.paths.socket(),
            message,
            ready_by_ms,
            reload_build,
            replaced_build,
            heartbeat_ms: Some(heartbeat_ms),
        };
        let text = serde_json::to_string_pretty(&record)
            .map_err(|error| io::Error::other(format!("encode activation record: {error}")))?;
        let path = self.paths.activation();
        frank_fs::durable_write::atomic_replace(&path, format!("{text}\n").as_bytes())
            .map_err(io::Error::other)
    }
}

