//! The wire side of frank's two JSONL protocols. `jsonl` frames records as LF-only lines.
//! `protocol` holds the daemon wire (versioned requests and server messages, with the M5
//! reservations for machine identity, error codes and session journals) and the stdio RPC
//! protocol that `frank --mode rpc` speaks. `transport` is the line stream both ends of the
//! daemon wire share and the one auth gate on it, and `client` is the one client every daemon
//! consumer uses. `session` runs one stdio command against a chat, with no stdin and no stdout, so
//! the rpc mode and the daemon serve the same dispatch. The crate carries types, framing, the
//! dispatch and the client; the daemon that serves them lives in `frank-daemon`, and the modes that
//! frame the stdio protocols live in `frank-cli` and `frank-headless`. `panel` serves the frank panel: one static
//! page, a JSON snapshot and an SSE stream, on a loopback socket.
//!
//! The `daemon` module holds the daemon's paths, locks, activation record, flag limits, build id
//! and the host token file, shared by both ends. `running` counts the running lanes for every surface.

pub(crate) mod bind;
pub mod board;
pub mod client;
pub(crate) mod client_close;
mod client_queued;
pub mod commands;
pub mod daemon;
pub mod forward;
pub(crate) mod forward_reap;
pub mod handlers;
pub mod host;
pub mod jsonl;
pub mod lane_client;
pub mod lane_revival;
pub mod panel;
pub mod peer_tools;
pub mod peers;
pub mod port;
pub mod project;
pub mod protocol;
pub(crate) mod protocol_stdio;
pub mod remote;
pub mod running;
pub mod session;
pub mod transport;
pub mod window;

pub use protocol::ForecastRow;
pub use transport::is_bad_record;
