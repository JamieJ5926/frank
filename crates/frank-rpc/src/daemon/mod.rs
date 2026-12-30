//! The daemon's shared contract: where its files live, its two locks, its activation record, the
//! flag limits the spawner passes and the build id both ends compare. Both `frank-daemon` (the
//! process) and `frank-daemon-control` (the spawner and client surface) need these, and `frank-rpc` is the
//! crate both are allowed to depend on, so there is one copy of each.

mod activation;
mod identity;
mod limits;
mod lock;
mod paths;
pub mod restart_log;
mod token;

pub use activation::{ActivationRecord, StateWord, read_record, with_record_lock};
pub use frank_types::{build_id, install_build_id};
pub use identity::same_build;
pub use limits::{DeviceConfig, GateConfig, Limits};
pub use lock::FileLock;
pub(crate) use paths::fit_socket_path;
pub use paths::{
    ACTIVATION_FILE, DaemonPaths, INBOX_FILE, LANE_DAEMON_SOCKET_ENV, LANE_DEPTH_ENV, LOCK_FILE,
    LOG_FILE, SESSION_JOBS_DIR, SOCKET_FILE, STARTUP_LOCK_FILE, TOKEN_FILE, pause_marker, paused,
    stop_marker,
};
pub use token::{TokenFile, random_hex, tokens_match};
