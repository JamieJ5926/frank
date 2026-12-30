//! `frank schedule` arguments.

use std::path::PathBuf;

use clap::{Args, Subcommand};

use crate::lane_args::SpawnArgs;

/// Manage recurring lane schedules.
#[derive(Debug, Args)]
pub struct ScheduleArgs {
    #[command(subcommand)]
    pub verb: ScheduleVerb,
}

#[derive(Debug, Subcommand)]
pub enum ScheduleVerb {
    /// Add a recurring lane schedule.
    #[command(group(clap::ArgGroup::new("cadence").required(true).multiple(false).args(["every", "cron"])))]
    Add {
        /// Repeat every N seconds (at least daemon.scheduleMinIntervalSecs, default 60).
        #[arg(long, value_name = "SECS")]
        every: Option<u64>,
        /// Cron cadence expression ('M H DOM MON DOW', five fields, UTC).
        #[arg(long, value_name = "EXPR")]
        cron: Option<String>,
        /// Explicit schedule ID. Defaults to an auto-generated ID.
        #[arg(long, value_name = "ID")]
        id: Option<String>,
        #[command(flatten)]
        spawn: Box<SpawnArgs>,
    },
    /// List recurring lane schedules.
    List {
        /// Print the schedules as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Remove a recurring lane schedule by ID.
    Remove {
        /// The schedule ID to remove.
        #[arg(value_name = "ID")]
        id: String,
        /// Print the outcome as one JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Compare the schedules a TOML file declares with the live ones, one line per declared row:
    /// registered, missing, or different with the fields that differ. Changes nothing without --apply,
    /// and never removes a live schedule the file does not name.
    Sync {
        /// The file that declares the schedules.
        #[arg(value_name = "FILE")]
        file: PathBuf,
        /// Add the missing schedules.
        #[arg(long)]
        apply: bool,
        /// With --apply, also replace each live schedule that differs from its row.
        #[arg(long, requires = "apply")]
        replace: bool,
        /// Look only at this declared schedule. Repeatable.
        #[arg(long, value_name = "ID")]
        only: Vec<String>,
    },
}
