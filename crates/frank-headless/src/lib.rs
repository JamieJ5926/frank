//! L6 headless session client, print, JSONL and stdio. It owns the session client that talks to the
//! daemon over frank-rpc; no chat, no setup, no tools, no TUI.

pub mod daemon_port;
pub mod daemon_rpc;
pub mod held;
pub mod json;
pub mod replay;
pub mod run;
pub mod signals;
