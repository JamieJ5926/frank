use std::path::Path;
use std::process::ExitCode;

use frank_settings::Settings;

use crate::exit::exit_code;
use crate::gate_args::GateArgs;

pub(crate) fn run(gate: &GateArgs, settings: &Settings, agent_dir: &Path) -> ExitCode {
    match gate {
        GateArgs::Devices { json } => {
            exit_code(super::gate_devices::run(settings, agent_dir, *json))
        }
    }
}
