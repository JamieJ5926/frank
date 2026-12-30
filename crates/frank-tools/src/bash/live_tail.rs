//! The live tail of a running bash call: the newest lines of its output, shown on the call's card
//! while it runs. The final result replaces it.

use std::sync::LazyLock;
use std::time::Duration;

use frank_fmt::truncate::truncate_tail_to;
use frank_machine::host::bash_config::BashConfig;
use frank_tool_trait::types::AgentToolResult;
use frank_types::{TextContent, UserContent};
use tokio::time::Instant;

pub(super) struct LiveTail {
    lines: usize,
    max_bytes: usize,
    every: Duration,
    /// The byte count of the output the last emitted tail was cut from.
    shown: u64,
}

impl LiveTail {
    pub(super) fn new(cfg: &BashConfig) -> Option<Self> {
        (cfg.live_tail_lines > 0).then(|| Self {
            lines: cfg.live_tail_lines,
            max_bytes: cfg.live_tail_bytes,
            every: Duration::from_millis(cfg.live_update_ms),
            shown: 0,
        })
    }

    pub(super) fn every(&self) -> Duration {
        self.every
    }

    /// The next point after now on a process-wide grid spaced `every` apart. Calls that wait on the
    /// same grid wake the process together instead of one by one.
    pub(super) fn next_due(&self) -> Instant {
        static ANCHOR: LazyLock<Instant> = LazyLock::new(Instant::now);
        let anchor = *ANCHOR;
        let now = Instant::now();
        let into = now.duration_since(anchor).as_nanos() % self.every.as_nanos();
        // `into` is at most the process's age, which fits in u64 nanoseconds for 584 years.
        now + (self.every - Duration::from_nanos(into as u64))
    }

    pub(super) fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Whether output that has `total` bytes so far has grown since the last tail was emitted.
    pub(super) fn moved(&self, total: u64) -> bool {
        total != self.shown
    }

    /// The tail to show for output that has `total` bytes so far, or `None` when nothing new
    /// is worth showing.
    pub(super) fn next(&mut self, total: u64, newest: &[u8]) -> Option<AgentToolResult> {
        if !self.moved(total) {
            return None;
        }
        let text = window(newest, self.lines, self.max_bytes);
        if text.is_empty() {
            return None;
        }
        self.shown = total;
        Some(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: None,
            is_error: false,
            terminate: false,
        })
    }
}

/// The last `lines` lines of `newest` within `max_bytes`, as text that starts and ends on whole
/// characters. A window can begin inside a multibyte character and can end inside one still being
/// written, so both ends are trimmed.
fn window(newest: &[u8], lines: usize, max_bytes: usize) -> String {
    let start = newest
        .iter()
        .position(|&b| (b & 0xC0) != 0x80)
        .unwrap_or(newest.len());
    let mut body = &newest[start..];
    body = match std::str::from_utf8(body) {
        Err(e) if e.error_len().is_none() => &body[..e.valid_up_to()],
        _ => body,
    };
    let body = body.strip_suffix(b"\n").unwrap_or(body);
    let text = String::from_utf8_lossy(body);
    truncate_tail_to(&text, lines, max_bytes).content
}

