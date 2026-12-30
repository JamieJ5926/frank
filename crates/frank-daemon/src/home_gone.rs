//! A scratch or lane-scoped daemon has no owner once its `--dir` is removed, so it exits.

use frank_machine::home_gone::Home;

/// End every process group this daemon started and exit at once. Nothing is removed by path or
/// written under the directory: the path may hold a new daemon's socket and records by now.
pub(crate) fn exit(home: &Home) -> ! {
    eprintln!(
        "frank-daemon: pid {}: daemon exit: its --dir {} is gone",
        std::process::id(),
        home.path().display()
    );
    frank_proc::process_groups::kill_all();
    std::process::exit(0)
}
