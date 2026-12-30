//! Daemon control verbs: start, stop, reload, status, log, the session commands that talk to
//! the running daemon, the host verbs (`host update` and its reload path), and the keep-awake
//! verb. Lifted from the old frank-modes slice at cd5a1377ec8. The daemon binary and the chat
//! are not in this crate: the installed-binary check and the chat's transcript and headless
//! paths are supplied by the caller.

pub mod attach;
pub mod awake;
pub mod daemon;
pub mod daemon_out;
pub mod daemon_pause;
pub mod daemon_probe;
pub mod daemon_restarts;
mod daemon_service;
pub mod exit_history;
mod send_no_wait;
pub mod daemon_spawn;
mod daemon_stop;
pub mod headless_resume;
pub mod host;
pub mod inbox_cmd;
pub mod limits;
pub mod session_close;
pub mod session_ctl;
