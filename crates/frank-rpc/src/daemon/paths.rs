//! Where a daemon keeps its socket, locks, activation record and log.
//!
//! Every name is derived from one directory, the `daemon.dir` setting resolved against the agent
//! directory, so two builds that disagree about `FRANK_CODING_AGENT_DIR` never share a daemon.
//!
//! Source: old Frank `crates/frank_daemon/src/paths.rs` (618 lines), only the socket, lock, log
//! and state paths. The landing, peer, profile and device paths are dropped, and the fixed
//! `~/.frank/daemon` and `FRANK_DAEMON_DIR` are replaced by the `daemon.dir` setting.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use frank_types::fnv1a_64;

/// The daemon's socket file inside the daemon directory.
pub const SOCKET_FILE: &str = "daemon.sock";
/// The lifetime lock: held by the running daemon for as long as it serves.
pub const LOCK_FILE: &str = "daemon.lock";
/// The startup lock: held by the process allowed to spawn a daemon.
pub const STARTUP_LOCK_FILE: &str = "startup.lock";
/// The activation record: pending, ready or failed, with the pid, build and socket.
pub const ACTIVATION_FILE: &str = "activation.json";
/// The daemon's own log. The spawner points the child's stdout and stderr at it.
pub const LOG_FILE: &str = "daemon.log";
/// The decision inbox's file: every item and the id counter, written by the daemon.
pub const INBOX_FILE: &str = "inbox.json";
/// The folder of live process group records: one file per group, holding its owner and leader identity.
pub const GROUPS_DIR: &str = "groups";
/// The folder of each lane's job journal: one `<lane>.json` per lane, holding the background jobs
/// the lane started, so a restarted daemon re-adopts them.
pub const JOBS_DIR: &str = "jobs";
/// The folder under `jobs/` of each chat session's job journal, `<session>.json`. It sits in a
/// subfolder so the lanes' sweep of `jobs/*.json` does not delete it.
pub const SESSION_JOBS_DIR: &str = "sessions";

/// The env variable every lane tool process carries the hosting daemon's socket path in, so a
/// lane's `frank daemon stop|restart` can refuse to act on its own host.
pub const LANE_DAEMON_SOCKET_ENV: &str = "FRANK_LANE_DAEMON_SOCKET";
/// The daemon sets this on every lane shell to the lane's depth (the value `LaneRun.depth` carries).
pub const LANE_DEPTH_ENV: &str = "FRANK_LANE_DEPTH";

/// The host token: the credential a connection on a listener that is not the local socket would
/// present. Created owner-only on the first daemon start; checked for TCP connections.
pub const TOKEN_FILE: &str = "token";

/// The pause marker: its existence in the daemon directory means no lane may start or continue.
/// `frank daemon pause` writes it and `frank daemon resume` removes it.
const PAUSE_FILE: &str = "PAUSED";

/// The operator-stop marker `frank daemon stop` leaves: while it exists no client starts a daemon.
const STOP_FILE: &str = "STOPPED";

/// The path of the operator-stop marker in the daemon directory `dir`.
pub fn stop_marker(dir: &Path) -> PathBuf {
    dir.join(STOP_FILE)
}

/// The path of the pause marker in the daemon directory `dir`.
pub fn pause_marker(dir: &Path) -> PathBuf {
    dir.join(PAUSE_FILE)
}

/// Whether the daemon directory `dir` holds the pause marker.
pub fn paused(dir: &Path) -> bool {
    pause_marker(dir).exists()
}

/// Longest socket path the kernel accepts, minus the terminator.
const SUN_PATH_MAX: usize = 103;

/// A daemon's directory and the files under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonPaths {
    dir: PathBuf,
}

impl DaemonPaths {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Resolve the `daemon.dir` setting against `agent_dir`. An empty setting means `daemon/`
    /// under the agent directory; `~` expands, and a relative path resolves against the agent
    /// directory.
    pub fn resolve(configured: &str, agent_dir: &Path) -> io::Result<Self> {
        let dir =
            frank_fs::path_utils::resolve_under(agent_dir, configured, "daemon", "daemon.dir")
                .map_err(|error| io::Error::new(io::ErrorKind::NotFound, error.to_string()))?;
        Ok(Self::new(dir))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn socket(&self) -> PathBuf {
        fit_socket_path(&self.dir.join(SOCKET_FILE))
    }

    pub fn lock(&self) -> PathBuf {
        self.dir.join(LOCK_FILE)
    }

    pub fn startup_lock(&self) -> PathBuf {
        self.dir.join(STARTUP_LOCK_FILE)
    }

    pub fn activation(&self) -> PathBuf {
        self.dir.join(ACTIVATION_FILE)
    }

    pub fn log(&self) -> PathBuf {
        self.dir.join(LOG_FILE)
    }

    pub fn inbox(&self) -> PathBuf {
        self.dir.join(INBOX_FILE)
    }

    pub fn groups(&self) -> PathBuf {
        self.dir.join(GROUPS_DIR)
    }

    pub fn jobs(&self) -> PathBuf {
        self.dir.join(JOBS_DIR)
    }

    /// The folder of chat sessions' job journals, one `<session>.json` each.
    pub fn session_jobs(&self) -> PathBuf {
        self.jobs().join(SESSION_JOBS_DIR)
    }

    /// Create the daemon directory when it is missing.
    pub fn ensure_dir(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)
    }
}

/// The socket path to bind. A directory deep enough to push the natural path past the kernel's
/// limit gets a short hashed path under the temp directory instead, so bind and connect agree on
/// one path.
pub(crate) fn fit_socket_path(natural: &Path) -> PathBuf {
    if natural.as_os_str().as_encoded_bytes().len() <= SUN_PATH_MAX {
        return natural.to_path_buf();
    }
    let hashed: OsString = format!(
        "frank-{:016x}.sock",
        fnv1a_64(natural.as_os_str().as_encoded_bytes())
    )
    .into();
    std::env::temp_dir().join(hashed)
}
