use frank_config::isolation::IsolationSettings;
use std::str::FromStr;

use frank_runtime::runtime::setup::Setup;
use frank_isolation::BackendKind;
use frank_isolation::lane::{self, LaneRequest};

use frank_daemon_control::daemon_out;

/// `frank task`: `spec` is `status`, `auto`, or a backend name. The lane runs the command, else
/// the message through `frank -p`, else only allocates and tears down the lane.
pub fn run(
    spec: &str,
    keep: bool,
    bounded: bool,
    command: Vec<String>,
    messages: Vec<String>,
    trust_override: Option<bool>,
) -> u8 {
    let setup = match Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => {
            daemon_out::error_line(format_args!("frank: {error:#}"));
            return 1;
        }
    };
    // `isolation.ssh.*` is global-only: a project layer must not point the lane at a host.
    let mut settings = setup.loaded.settings.get::<IsolationSettings>().clone();
    settings.ssh = setup
        .global_only
        .settings
        .get::<IsolationSettings>()
        .ssh
        .clone();
    if spec == "status" {
        return match daemon_out::settle(daemon_out::line(lane::status(&settings))) {
            Ok(()) => 0,
            Err(error) => {
                daemon_out::error_line(format_args!("frank: write stdout: {error}"));
                1
            }
        };
    }
    let backend = match spec {
        "" | "auto" => None,
        name => match BackendKind::from_str(name) {
            Ok(kind) => Some(kind),
            Err(_) => {
                daemon_out::error_line(format_args!("frank: unknown isolation backend {name}"));
                return 2;
            }
        },
    };
    let request = LaneRequest {
        backend,
        keep,
        bounded,
        command,
        message: (!messages.is_empty()).then(|| messages.join(" ")),
        argv_max_chars: setup
            .loaded
            .settings
            .get::<frank_settings::chat::ChatSettings>()
            .exit_sender_argv_max_chars,
    };
    match lane::run(&settings, &setup.agent_dir, &request) {
        Ok(code) => code,
        Err(error) => {
            daemon_out::error_line(format_args!("frank: {error:#}"));
            1
        }
    }
}
