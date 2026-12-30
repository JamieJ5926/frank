use std::path::PathBuf;

use clap::{Args, Subcommand};

#[derive(Debug, Subcommand)]
pub enum BuildCmd {
    /// Run COMMAND in the worktree at --scope, or wait for an identical request already running there.
    Request(BuildArgs),
    /// Turn builds on another machine on or off, or print how a build would run.
    Remote {
        #[command(subcommand)]
        cmd: RemoteCmd,
    },
}

#[derive(Debug, Subcommand)]
pub enum RemoteCmd {
    /// Run the next build-slot checking-class cargo commands on `build.remote.machine`.
    /// With MACHINE, also set that key to the `[machines.MACHINE]` row to build on.
    On {
        /// The `[machines.NAME]` row to build on; without it `build.remote.machine` keeps its value.
        machine: Option<String>,
    },
    /// Run every cargo command on this machine again. This is the default.
    Off,
    /// Print whether remote builds are on and which machine they name.
    Status,
    /// Print the resolved `build.remote` values as `KEY=value` shell lines. The build-slot and scratch
    /// scripts read this; the output is not for people.
    Print {
        /// The cargo target triple whose route to print; omitted, the default machine.
        #[arg(long)]
        target: Option<String>,
    },
}

#[derive(Debug, Args)]
pub struct BuildArgs {
    /// The worktree the command runs in and is keyed by.
    #[arg(long, value_name = "DIR")]
    pub scope: PathBuf,
    /// The command and its arguments. `--` is required, so a hyphen-leading argument such as `-c` is not a flag.
    #[arg(last = true, required = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}
