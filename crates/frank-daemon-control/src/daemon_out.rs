//! Stdout for the `frank lane`, `frank daemon`, `frank task` and `frank sessions query` commands. Rust ignores SIGPIPE, and
//! `println!` panics on any write error, so a reader that has gone (`frank daemon ps | head -n 0`)
//! or a full disk would abort the command with a backtrace. These helpers return the error instead:
//! a closed pipe ends the command quietly, and any other failure becomes one error line.

use std::fmt::Display;
use std::io::{self, ErrorKind, Write};
use std::process::ExitCode;

/// One line on stdout, flushed so a failing disk is seen on this line and not at exit.
pub fn line(text: impl Display) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{text}")?;
    out.flush()
}

/// One line on stderr. It is the last place a failure can be reported, so a failed write is
/// dropped; `eprintln!` would panic on it as `println!` does.
pub fn error_line(text: impl Display) {
    let _ = writeln!(io::stderr().lock(), "{text}");
}

/// A closed pipe is the reader's choice, not an error.
pub fn settle(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(()),
        other => other,
    }
}

/// The exit code for a command whose output is done: `success` when every write landed or the
/// reader closed the pipe, otherwise one error line and a failure.
pub fn code(result: io::Result<()>, success: ExitCode) -> ExitCode {
    match settle(result) {
        Ok(()) => success,
        Err(error) => {
            eprintln!("frank: write stdout: {error}");
            ExitCode::FAILURE
        }
    }
}
