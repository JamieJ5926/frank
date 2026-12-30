use std::fmt::Write as _;

/// The start trace's settings, read once per process: whether `FRANK_START_TRACE` is set, and the
/// floor in milliseconds below which `FRANK_TRACE_MIN_MS` drops a step.
pub(in crate::app) fn trace_settings() -> &'static (bool, u128) {
    static SETTINGS: std::sync::OnceLock<(bool, u128)> = std::sync::OnceLock::new();
    SETTINGS.get_or_init(|| {
        let on = std::env::var_os("FRANK_START_TRACE").is_some();
        let floor = std::env::var("FRANK_TRACE_MIN_MS")
            .ok()
            .and_then(|ms| ms.parse::<u128>().ok())
            .unwrap_or(0);
        (on, floor)
    })
}
/// Whether the start trace is on, for the two steps whose label is formatted and would otherwise
/// allocate one on every pass of the loop.
pub(in crate::app) fn tracing() -> bool {
    trace_settings().0
}

thread_local! {
    /// The `panel: ` lines of the rebuild in progress. The panel steps share one start, so a write
    /// per step would be charged to the next step's time.
    static HELD: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Records one step of the chat's startup and loop, from `at` to now, when the trace is on and the
/// step clears the floor. `panel: ` lines are held and written together at `panel: total`.
pub(in crate::app) fn start_trace(step: &str, at: std::time::Instant) {
    let (on, floor) = *trace_settings();
    if !on {
        return;
    }
    let elapsed = at.elapsed().as_millis();
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    HELD.with_borrow_mut(|held| {
        let panel = step.starts_with("panel: ");
        if panel {
            if elapsed >= floor {
                // Writing to a String cannot fail.
                let _ = writeln!(held, "[start] {step} {elapsed}ms {epoch}");
            }
            // The floor may drop the total's own line; it still ends the rebuild.
            if step != "panel: total" {
                return;
            }
        }
        // Any other step also writes what a rebuild that returned early left held.
        if !held.is_empty() {
            eprint!("{held}");
            held.clear();
        }
        if !panel && elapsed >= floor {
            eprintln!("[start] {step} {elapsed}ms {epoch}");
        }
    });
}
