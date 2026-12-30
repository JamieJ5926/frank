//! `frank init`: seeds the agent directory from the shipped seed directory.

use std::path::Path;
use std::process::ExitCode;

use super::refuse_lane_write;
use crate::exit::exit_code;

/// Runs `frank init`, copying the missing seed units into the agent directory.
pub(crate) async fn run(
    seed_from: Option<&Path>,
    installed_seed: bool,
    trust_override: Option<bool>,
) -> ExitCode {
    exit_code(
        frank_update::init::run(
            trust_override,
            seed_from,
            installed_seed,
            frank_archive::session_archive::archive_path,
        )
        .await,
    )
}

/// Runs `frank init --host`, copying the drive-frank skill into the named host's skills folder, or
/// listing the hosts when `name` is empty.
pub(crate) fn host(name: &str, project: bool, dry_run: bool) -> ExitCode {
    exit_code(frank_update::init::host(name, project, dry_run))
}

/// Runs `frank init --volume NAME`, setting up the work volume NAME on a Mac.
pub(crate) fn volume(name: &str, trust_override: Option<bool>) -> ExitCode {
    exit_code(refuse_lane_write().and_then(|()| frank_update::init::volume(name, trust_override)))
}
