//! The chat's daemon client. It resolves which session a chat opens, starts the daemon when none
//! answers, connects the chat to it, and keeps that connection through a reattach. The host
//! environment and the daemon-start seam live in [`env`], and the RPC wait timings the stall line
//! reads live in [`rpc_wait`].

pub mod daemon_target;
pub mod env;
pub mod remote;
pub mod rpc_wait;

// The integration test in tests/ uses tempfile; the lib's test target does not.
