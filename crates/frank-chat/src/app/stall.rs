//! One `stall` line in the chat process log when a loop turn's slowest phase exceeds
//! `chat.stallMs`. The sink is `frank_machine::process_log` (the same `chat.log`); this module
//! does not open a second file.
//!
//! Source: none (new code). The threshold shape follows jcode
//! `crates/jcode-tui/src/tui/ui_frame_metrics.rs` `slow_frame_threshold_ms` (default 40, env
//! override). Frank keeps the threshold in `chat.stallMs` and writes the existing process log
//! instead of a warning ring.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use frank_types::AgentEvent;
use ratatui::layout::{Rect, Size};

/// The proof hook sleeps once, so a streamed reply is not blocked on every event.
static INJECTED: AtomicBool = AtomicBool::new(false);

// The key sub-phase now awaiting a daemon RPC on this thread, named on the stall line.
// Set by `keys.rs` before a key-driven RPC await and taken (and cleared) by [`commit`]:
// the stall line is written at the flush after `on_key` returns, so a guard dropped at
// the call site would clear it too early.
thread_local! {
    static KEY_SUB: std::cell::Cell<&'static str> = std::cell::Cell::new("");
    // The largest step of the layout phase, of the paint phase and of a mouse input recorded so far
    // this turn, each (name, ms). `commit` takes the slot of the winning phase and clears all, so a step never
    // outlives the turn or frame that recorded it.
    static LAYOUT_STEP: std::cell::Cell<(&'static str, u128)> = std::cell::Cell::new(("", 0));
    static PAINT_STEP: std::cell::Cell<(&'static str, u128)> = std::cell::Cell::new(("", 0));
    static MOUSE_STEP: std::cell::Cell<(&'static str, u128)> = std::cell::Cell::new(("", 0));
}

/// Milliseconds since `mark`; moves `mark` to now.
fn since(mark: &mut Instant) -> u128 {
    let now = Instant::now();
    let ms = now.saturating_duration_since(*mark).as_millis();
    *mark = now;
    ms
}

/// Keeps the larger step, or the first one when the slot is empty, so a named step of 0 ms is
/// still named. A `&'static str` and a `Cell` store: no allocation on the non-stalled path.
fn record_step(
    slot: &'static std::thread::LocalKey<std::cell::Cell<(&'static str, u128)>>,
    name: &'static str,
    ms: u128,
) {
    slot.with(|cell| {
        let (recorded, best) = cell.get();
        if recorded.is_empty() || ms > best {
            cell.set((name, ms));
        }
    });
}

/// Records the step `name` as the layout time since `mark`, and moves `mark` to now. Each call
/// owns the span from the previous record to this one, so the steps of `Ui::render` cover every
/// span between its `trace_at` and `phase_layout_ms`.
pub(super) fn step_layout(name: &'static str, mark: &mut Instant) {
    record_step(&LAYOUT_STEP, name, since(mark));
}

/// Drops the paint step of an earlier frame of this turn: the paint time on the stall line is the
/// last frame's, so its step must be too.
pub(super) fn begin_paint() {
    PAINT_STEP.with(|cell| cell.set(("", 0)));
}

/// Records the step `name` as the paint time since `mark`, and moves `mark` to now. The steps of
/// `Ui::render` cover every span between its `paint_at` and `phase_paint_ms`.
pub(super) fn step_paint(name: &'static str, mark: &mut Instant) {
    record_step(&PAINT_STEP, name, since(mark));
}

/// Records the step `name` as the mouse-input time since `mark`, and moves `mark` to now. Same
/// largest-step slot as [`step_layout`], read only when the `input` phase wins the stall line.
pub(super) fn step_mouse(name: &'static str, mark: &mut Instant) {
    record_step(&MOUSE_STEP, name, since(mark));
}

/// Takes the largest step of the winning `phase` and clears every slot. `("-", 0)` when nothing
/// was timed in that phase.
fn take_step(phase: &str) -> (&'static str, u128) {
    let take = |slot: &'static std::thread::LocalKey<std::cell::Cell<(&'static str, u128)>>| {
        slot.with(|cell| {
            let value = cell.get();
            cell.set(("", 0));
            value
        })
    };
    let layout = take(&LAYOUT_STEP);
    let paint = take(&PAINT_STEP);
    let mouse = take(&MOUSE_STEP);
    let (name, ms) = match phase {
        "layout" => layout,
        "paint" => paint,
        "input" => mouse,
        _ => ("", 0),
    };
    if name.is_empty() {
        ("-", 0)
    } else {
        (name, ms)
    }
}

/// Names the sub-phase `name` for the stall line this key pass will write. First-wins within a
/// key pass: a later call does not overwrite a sub-phase already recorded, so the first key path
/// a press takes is the one the stall line names. Clearing ([`take_key_sub`] via [`commit`], or
/// [`clear_key_sub`]) resets it for the next pass.
pub(super) fn set_key_sub(name: &'static str) {
    KEY_SUB.with(|sub| {
        let current = sub.get();
        if current.is_empty() || current == "-" {
            sub.set(name);
        }
    });
}

/// Clears the key sub-phase. The flush at key-pass end calls it after [`commit`] took it.
pub(super) fn clear_key_sub() {
    KEY_SUB.with(|sub| sub.set(""));
}

fn take_key_sub() -> &'static str {
    KEY_SUB.with(|sub| {
        let name = sub.get();
        sub.set("");
        if name.is_empty() { "-" } else { name }
    })
}

/// `FRANK_CHAT_EVENT_BLOCK_MS`, read once on the first event: the milliseconds to sleep at the start
/// of the first daemon-event handler. Absent or `0` does nothing.
static EVENT_BLOCK_MS: OnceLock<u64> = OnceLock::new();

/// Sleeps the `FRANK_CHAT_EVENT_BLOCK_MS` milliseconds once. The done-when injects a stall without a debugger.
pub(super) fn inject_event_block() {
    let ms = *EVENT_BLOCK_MS.get_or_init(|| {
        std::env::var("FRANK_CHAT_EVENT_BLOCK_MS")
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok())
            .unwrap_or(0)
    });
    if ms == 0 || INJECTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// Variant name of an agent event, the `event=` field of a stall line. A literal per variant, so an
/// event costs no formatting.
pub(super) fn agent_kind(event: &AgentEvent) -> &'static str {
    match event {
        AgentEvent::AgentStart => "AgentStart",
        AgentEvent::AgentEnd { .. } => "AgentEnd",
        AgentEvent::TurnStart => "TurnStart",
        AgentEvent::TurnEnd { .. } => "TurnEnd",
        AgentEvent::RetryScheduled { .. } => "RetryScheduled",
        AgentEvent::RetryFinished { .. } => "RetryFinished",
        AgentEvent::CompactionStart => "CompactionStart",
        AgentEvent::Compaction { .. } => "Compaction",
        AgentEvent::FixedContextNote { .. } => "FixedContextNote",
        AgentEvent::MessageStart { .. } => "MessageStart",
        AgentEvent::MessageUpdate { .. } => "MessageUpdate",
        AgentEvent::MessageEnd { .. } => "MessageEnd",
        AgentEvent::RequestEnvelope { .. } => "RequestEnvelope",
        AgentEvent::Call { .. } => "Call",
        AgentEvent::CachePrefix { .. } => "CachePrefix",
        AgentEvent::ToolExecutionStart { .. } => "ToolExecutionStart",
        AgentEvent::ToolExecutionUpdate { .. } => "ToolExecutionUpdate",
        AgentEvent::ToolExecutionEnd { .. } => "ToolExecutionEnd",
        AgentEvent::BriefAmended { .. } => "BriefAmended",
    }
}

/// Phases of one loop turn. A phase that did not run stays 0.
pub(super) struct Phases {
    pub input_ms: u128,
    pub daemon_ms: u128,
    pub layout_ms: u128,
    pub paint_ms: u128,
}

/// Append one line when the slowest phase is over `stall_ms`. Under the threshold writes nothing.
pub(super) fn commit(stall_ms: u64, lanes: usize, event: &str, phases: Phases) {
    // Taken (and cleared) even on a fast turn, so a sub-phase never outlives its key pass.
    let sub = take_key_sub();
    let ranked = [
        ("input", phases.input_ms),
        ("daemon_event", phases.daemon_ms),
        ("layout", phases.layout_ms),
        ("paint", phases.paint_ms),
    ];
    let (phase, ms) = ranked
        .into_iter()
        .max_by_key(|(_, ms)| *ms)
        .unwrap_or(("input", 0));
    // Taken (and cleared) even on a fast turn, so a step never outlives its turn or frame.
    let (step, step_ms) = take_step(phase);
    // A fast turn must keep the RPC wait for the stall line that finally writes it.
    if ms <= u128::from(stall_ms) {
        return;
    }
    // The key bucket belongs to input lines: waits recorded while the thread was in a key
    // phase, including a spawn_local job that completes during a key suspension. Waits
    // recorded outside a key phase go to the global bucket and appear on the next
    // non-input stall line, never misattributed to event=key. The other bucket is left
    // untouched for its own next stall line.
    let (rpc, slowest) = if phase == "input" {
        frank_chat_remote::rpc_wait::take_key_rpc_wait()
    } else {
        frank_chat_remote::rpc_wait::take_rpc_wait()
    };
    let line = format!(
        "stall phase={phase} event={event} ms={ms} lanes={lanes} sub={sub} rpc_wait_ms={rpc} rpc={slowest} step={step} step_ms={step_ms}"
    );
    let _ = frank_machine::process_log::write_line(&line);
}

/// Elapsed milliseconds since `started`.
pub(super) fn elapsed_ms(started: Instant) -> u128 {
    started.elapsed().as_millis()
}

/// A card or mode change writes at most once per this gap. It bounds card-move churn in the log:
/// a drag or a resize moves the card every frame, and one line per frame would bury the log.
const LAYOUT_LOG_MIN_GAP: Duration = Duration::from_secs(1);
/// The window the `chat.layoutLogPerMinute` cap counts over.
const LAYOUT_LOG_WINDOW: Duration = Duration::from_secs(60);

/// What `frank-chat` reads from the HUD for one frame: the geometry of the card as painted.
pub(super) struct HudFacts {
    /// Terminal width and height in cells.
    pub term: (u16, u16),
    pub mode: String,
    pub place: String,
    /// The requested HUD width, from `[panel] hudCols`.
    pub cols: usize,
    /// The card rect the frame painted, `None` when no card is drawn.
    pub card: Option<Rect>,
    /// HUD rows wider than the card's content width at paint time.
    pub unclipped_rows: usize,
    /// Tab ids in strip order, comma-joined. Empty when none.
    pub tabs: String,
}

/// The last terminal size and HUD line written, and the instants of the lines written in the last
/// minute. Process-wide: one chat paints one terminal.
struct LayoutLog {
    size: Option<(u16, u16)>,
    /// The last HUD line written, with the terminal size it was written at.
    hud: Option<((u16, u16), String)>,
    writes: VecDeque<Instant>,
}

static LAYOUT_LOG: Mutex<LayoutLog> = Mutex::new(LayoutLog {
    size: None,
    hud: None,
    writes: VecDeque::new(),
});

fn layout_log_guard() -> MutexGuard<'static, LayoutLog> {
    LAYOUT_LOG.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LayoutLog {
    /// Record one write when the cap allows it. `false` means the caller must not write.
    fn admit(&mut self, now: Instant, per_minute: u64) -> bool {
        while self
            .writes
            .front()
            .is_some_and(|written| now.saturating_duration_since(*written) >= LAYOUT_LOG_WINDOW)
        {
            self.writes.pop_front();
        }
        let used = u64::try_from(self.writes.len()).unwrap_or(u64::MAX);
        if used >= per_minute {
            return false;
        }
        self.writes.push_back(now);
        true
    }

    /// The HUD line to write for this frame, or `None`. A terminal resize writes at once. A card
    /// or mode change waits for `LAYOUT_LOG_MIN_GAP` since the last write. Overflow is part of the
    /// line, so an overflow change waits for the same gap as a card change. The last line is kept
    /// only when one is written, so a throttled change is written later.
    fn next_line(&mut self, facts: &HudFacts, now: Instant, per_minute: u64) -> Option<String> {
        let line = hud_line(facts);
        let term_changed = self
            .hud
            .as_ref()
            .is_none_or(|(term, _)| *term != facts.term);
        let changed = self.hud.as_ref().is_none_or(|(_, last)| *last != line);
        let gap_passed = self
            .writes
            .back()
            .is_none_or(|written| now.saturating_duration_since(*written) >= LAYOUT_LOG_MIN_GAP);
        let due = term_changed || (changed && gap_passed);
        if !due || !self.admit(now, per_minute) {
            return None;
        }
        self.hud = Some((facts.term, line.clone()));
        Some(line)
    }
}

/// `overflow=true`: the card's right edge is past the terminal, it is wider than the requested
/// columns, or a row is clipped by the card's width.
fn overflow(facts: &HudFacts) -> bool {
    facts
        .card
        .is_some_and(|card| card.right() > facts.term.0 || usize::from(card.width) > facts.cols)
        || facts.unclipped_rows > 0
}

fn hud_line(facts: &HudFacts) -> String {
    let (width, height) = facts.term;
    let (card, right) = match facts.card {
        Some(card) => (
            format!("{},{},{},{}", card.x, card.y, card.width, card.height),
            card.right().to_string(),
        ),
        None => ("none".to_owned(), "-".to_owned()),
    };
    let tabs = if facts.tabs.is_empty() {
        "-"
    } else {
        facts.tabs.as_str()
    };
    format!(
        "hud geometry: term={width}x{height} mode={} place={} cols={} card={card} right_edge={right} overflow={} tabs={tabs}",
        facts.mode,
        facts.place,
        facts.cols,
        overflow(facts),
    )
}

/// The cell size in pixels, from the window size. `None` when the query fails or reports zero
/// pixels.
fn cell_px() -> Option<(u16, u16)> {
    match ratatui::crossterm::terminal::window_size() {
        Ok(ws) if ws.columns > 0 && ws.rows > 0 && ws.width > 0 && ws.height > 0 => {
            let fw = ws.width / ws.columns;
            let fh = ws.height / ws.rows;
            (fw > 0 && fh > 0).then_some((fw, fh))
        }
        _ => None,
    }
}

/// Write the `terminal size` line when the size changed. It writes at once, under the cap.
pub(super) fn note_terminal_size(size: Size, per_minute: u64) {
    let term = (size.width, size.height);
    let mut log = layout_log_guard();
    if log.size == Some(term) || !log.admit(Instant::now(), per_minute) {
        return;
    }
    log.size = Some(term);
    let cell = match cell_px() {
        Some((fw, fh)) => format!("{fw}x{fh}"),
        None => "unknown".to_owned(),
    };
    let _ = frank_machine::process_log::write_line(&format!(
        "terminal size: term={}x{} cell_px={cell}",
        term.0, term.1
    ));
}

/// Write the `hud geometry` line for this frame when `next_line` decides it is due.
pub(super) fn layout_log(facts: HudFacts, per_minute: u64) {
    let mut log = layout_log_guard();
    if let Some(line) = log.next_line(&facts, Instant::now(), per_minute) {
        let _ = frank_machine::process_log::write_line(&line);
    }
}

