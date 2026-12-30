use super::CHAT_EXIT_GAP;
use anyhow::Result;

/// One exit line. A signal already cancelled `leaving`, so the signal path in `main` writes the
/// reason and this does not also write `quit`.
pub(super) fn note_chat_end(result: &Result<()>, hung_up: bool, leaving: bool, sighup: Option<&str>) {
    CHAT_EXIT_GAP.store(false, std::sync::atomic::Ordering::SeqCst);
    if leaving {
        return;
    }
    if hung_up {
        // The tty watcher can win the select against `Signals::recv`. The sender is already in
        // the slot `Signals::new` installed; take it here so that SIGHUP still names its pid.
        frank_machine::process_log::note_exit("frank", sighup.unwrap_or("signal SIGHUP"));
        return;
    }
    match result {
        Ok(()) => frank_machine::process_log::note_exit("frank", "quit"),
        Err(error) => frank_machine::process_log::note_exit("frank", &format!("error: {error:#}")),
    }
}
