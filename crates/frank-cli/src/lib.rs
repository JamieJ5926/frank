//! The `frank` binary's library: argument parsing, the daemon port this
//! binary supplies, and the print and json dispatch.

pub mod accounts_args;
pub mod args;
pub mod bench;
pub mod bench_args;
pub mod build_args;
pub mod chan_args;
mod commands;
mod diagnostics_seams;
pub mod daemon_args;
pub mod factory_args;
pub mod daemon_port;
pub mod early;
mod exit;
pub mod ext_args;
pub mod gate_args;
pub mod host_args;
pub mod inbox_args;
pub mod intake_args;
mod lane_args;
pub mod mcp_args;
pub mod models_args;
pub mod orch_args;
pub mod plugin_args;
pub mod prewalk_args;
mod print_options;
pub mod proxy_args;
pub mod replay_args;
pub mod role_args;
pub mod run;
pub mod schedule_args;
pub mod session_args;
pub mod share_args;
mod stdio_seams;
pub mod task_args;
pub mod ttft_args;
pub mod update_args;
