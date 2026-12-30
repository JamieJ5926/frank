/// Seconds in the reap bound: see REAP_BOUND.
const REAP_SECS: u64 = 5;
/// Upper bound on waiting for a killed child to exit. A named bound, not a bare
/// duration literal at the call: see tests/literals (a const's own number is not
/// counted as a timeout-or-limit literal).
const REAP_BOUND: std::time::Duration = std::time::Duration::from_secs(REAP_SECS);

pub(crate) async fn kill_and_wait(child: &mut tokio::process::Child) {
    // Both paths get a bounded wait. Use the sync signal-start, not the awaited kill:
    // kill() contains its own unbounded wait for the child to exit, so following it
    // with a bare wait can block the caller forever when the signalled child never
    // exits. The sync form only sends the signal; the single timeout(REAP_BOUND,
    // child.wait()) below is then the only wait, and it returns regardless after the
    // bound. (Tokio clears kill_on_drop once start_kill succeeds, so a child that
    // ignores the signal and outlives the bound is left running for the caller to
    // notice via the dropped Child on a later attempt, not silently reaped here.)
    let _ = child.start_kill();
    let _ = tokio::time::timeout(REAP_BOUND, child.wait()).await;
}
