//! The `frank-daemon` binary: take the log, then a thin call into the library.
//!
//! `frank daemon start` spawns this binary; nothing else starts it. Its build identity is
//! frank-build-stamp's and its protocols are frank-providers', the same two `frank` uses. The log is
//! taken before the first line anything can write, so an argument error is stamped and rotated like
//! every other line (`frank_daemon::log`).

use std::process::ExitCode;

use frank_build_stamp::BUILD_ID;

#[cfg(feature = "dhat-heap")]
mod heap_profile;
#[cfg(feature = "dhat-heap")]
use dhat as _;

fn main() -> ExitCode {
    // The first statement: the profile covers the whole process and is written when main returns.
    #[cfg(feature = "dhat-heap")]
    let _heap_profile = heap_profile::start();
    // A hidden Landlock-wrapper argv runs here and never returns.
    frank_runtime::init_landlock_exec();
    // A hidden exec-helper argv runs here and never returns.
    frank_daemon::init_exec_helper();
    // Before any thread starts: takes the reload's carry out of the environment (an earlier issue).
    // SAFETY: only `init_exec_helper` ran before this, and it starts no thread.
    unsafe { frank_daemon::take_exec_carry() };
    // Before any settings load: an install can flip the launcher symlink while this process runs.
    frank_runtime::pin_shipped_dirs();
    // The daemon runs every turn, so it installs the protocols too: without them a model
    // resolves in the client and not in the process that calls it.
    if let Err(err) = frank_providers::install() {
        frank_daemon::log::exiting(&format!("install the providers: {err:#}"));
        return ExitCode::FAILURE;
    }
    frank_rpc::daemon::install_build_id(BUILD_ID);
    frank_runtime::prompt::install_doc_source(frank_docs::paths(), frank_docs::page);
    // `std::env::args` would panic on a non-UTF-8 argument, before the log is taken: a directory name can
    // carry one, so refuse it through the same stamped exit line an argument error takes.
    let mut args = Vec::new();
    for arg in std::env::args_os().skip(1) {
        match arg.into_string() {
            Ok(arg) => args.push(arg),
            Err(arg) => {
                frank_daemon::log::exiting(&format!("argument {arg:?} is not UTF-8"));
                return ExitCode::from(2);
            }
        }
    }
    if args
        .first()
        .is_some_and(|arg| arg == frank_daemon::archive_loop::PASS_FLAG)
    {
        return frank_daemon::archive_loop::run_child(&args[1..]);
    }
    let log = match frank_daemon::log::install_from_args(&args) {
        Ok(log) => log,
        Err(error) => {
            frank_daemon::log::exiting(&error.to_string());
            return ExitCode::from(2);
        }
    };
    // A reloaded image arms its own deadline here, before anything in it can block on the way to Ready.
    if let Some(paths) = frank_daemon::log::daemon_paths_from_args(&args) {
        frank_daemon_control::daemon_spawn::arm_reload_deadline(&paths);
    }
    let code = frank_daemon::run_from_args(&args);
    // The profile is written when its guard drops, and dhat reports a failed write on stderr only, so
    // the guard goes while the log still relays fd 2.
    #[cfg(feature = "dhat-heap")]
    drop(_heap_profile);
    // Dropping the log flushes stdout, closes the pipe and joins the relay, so the last line is on
    // disk before the process leaves.
    drop(log);
    code
}
