use std::io::Write;
use std::process::ExitCode;

/// Turns a runner's result into the process exit code. An error prints `frank: {error:#}`.
pub(crate) fn exit_code<E: std::fmt::Display>(result: Result<(), E>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Written to the stream, not `eprintln!`, which panics when a hung-up tty refuses it.
            let _ = writeln!(std::io::stderr(), "frank: {error:#}");
            ExitCode::FAILURE
        }
    }
}
