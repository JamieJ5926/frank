use std::path::Path;
use std::process::ExitCode;

use frank_config::app::AppDoc;
use frank_settings::build::BuildSettings;
use frank_settings::{Loaded, Settings};

use super::lane_guarded;
use crate::build_args::{BuildArgs, BuildCmd, RemoteCmd};
use crate::exit::exit_code;

pub(crate) fn run(
    cmd: &BuildCmd,
    app: &AppDoc,
    settings: &Settings,
    agent_dir: &Path,
    global_file: &Path,
    reload: &dyn Fn() -> anyhow::Result<Box<Loaded>>,
) -> ExitCode {
    match cmd {
        BuildCmd::Request(BuildArgs { scope, command }) => {
            match frank_update::build_cmd::run(
                agent_dir,
                settings.get::<BuildSettings>(),
                scope,
                command,
            ) {
                Ok(code) => code,
                Err(error) => exit_code(Err::<(), _>(error)),
            }
        }
        BuildCmd::Remote { cmd } => match cmd {
            RemoteCmd::On { machine } => lane_guarded(app, || {
                exit_code(frank_update::build_cmd::remote_on(
                    machine.as_deref(),
                    global_file,
                    reload,
                ))
            }),
            RemoteCmd::Off => lane_guarded(app, || {
                exit_code(frank_update::build_cmd::remote_off(global_file, reload))
            }),
            RemoteCmd::Status => exit_code(frank_update::build_cmd::remote_status(settings)),
            RemoteCmd::Print { target } => exit_code(frank_update::build_cmd::remote_print(
                settings,
                target.as_deref(),
            )),
        },
    }
}
