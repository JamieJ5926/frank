//! The subcommands this binary runs. Each module holds the runner for one `frank` subcommand.
pub(crate) mod accounts;
pub(crate) mod acp;
pub(crate) mod acp_client;
pub(crate) mod agents;
pub(crate) mod approvals;
pub(crate) mod awake;
pub(crate) mod balance;
pub(crate) mod backup;
pub(crate) mod bench;
pub(crate) mod chat;
pub(crate) mod build;
pub(crate) mod chan;
pub(crate) mod config;
mod balance_disk;
mod balance_slot;
mod balance_time;
mod config_force;
mod config_seat;
pub(crate) mod config_validate;
pub(crate) mod curation;
pub(crate) mod daemon;
pub(crate) mod doctor;
pub(crate) mod ext;
pub(crate) mod factory;
pub(crate) mod gate;
pub(crate) mod gate_devices;
pub(crate) mod host;
pub(crate) mod import;
pub(crate) mod init;
pub(crate) mod inbox;
pub(crate) mod intake;
pub(crate) mod kb;
pub(crate) mod lane;
pub(crate) mod land;
pub(crate) mod list;
pub(crate) mod login;
pub(crate) mod model;
pub(crate) mod msg;
pub(crate) mod panel;
pub(crate) mod orch;
pub(crate) mod profile;
pub(crate) mod provider;
pub(crate) mod mcp;
pub(crate) mod models;
mod models_fields;
pub(crate) mod plugin;
pub(crate) mod prompt;
/// The `frank proxy` runner: the server, and the `--rows` listing of the running proxy's calls.
pub(crate) mod proxy;
pub(crate) mod replay;
pub(crate) mod rules;
pub(crate) mod seats;
pub(crate) mod role;
mod role_use_check;
pub(crate) mod role_use_list;
pub(crate) mod role_write;
pub(crate) mod roots;
pub(crate) mod schedule;
pub(crate) mod session;
pub(crate) mod sessions;
pub(crate) mod share;
pub(crate) mod status;
pub(crate) mod task;
pub(crate) mod todos;
pub(crate) mod ttft;
pub(crate) mod studio;
pub(crate) mod update;
pub(crate) mod usage;
pub(crate) mod vault;

pub(crate) use crate::exit::exit_code;

use std::process::ExitCode;

use frank_config::app::AppDoc;

/// Runs a settings write only when the process may write: a lane tool process (an earlier issue, an earlier issue,
/// an earlier issue) is refused by `refuse_lane_live_write` before anything is written, and its error is
/// printed.
pub(crate) fn lane_guarded(app: &AppDoc, write: impl FnOnce() -> ExitCode) -> ExitCode {
    match frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, app)
    {
        Ok(()) => write(),
        Err(error) => crate::exit::exit_code(Err(error)),
    }
}

pub(crate) fn refuse_lane_write() -> anyhow::Result<()> {
    let app = frank_config::app::load(|_| Ok(()))?;
    frank_config::app::refuse_lane_live_write(frank_rpc::daemon::LANE_DAEMON_SOCKET_ENV, &app)
}

/// Runs a write behind the lane guard: the write runs only when `refuse_lane_write` allows it.
pub(crate) fn guarded_write(write: impl FnOnce() -> ExitCode) -> ExitCode {
    match refuse_lane_write() {
        Ok(()) => write(),
        Err(error) => exit_code(Err(error)),
    }
}
