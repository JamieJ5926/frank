//! `frank list`: checks what the install can load, run over `frank_commands::list_themes`.
use std::process::ExitCode;

use frank_commands::list_themes;

use crate::args::ListCmd;

pub(crate) fn run(cmd: &ListCmd, trust_override: Option<bool>) -> ExitCode {
    let result = match cmd {
        ListCmd::Themes => list_themes::run(trust_override),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("frank: {error:#}");
            ExitCode::FAILURE
        }
    }
}
