//! Paces a streamed reply's reveal at a smooth rate.
//!
//! Providers feed text deltas with very different cadences. Anthropic coalesces deltas into
//! larger chunks that arrive in bursts with gaps, so revealing each burst the instant it arrives
//! stair-steps: a clump of text pops in, then nothing for several frames, then another clump.
//!
//! The buffer decouples arrival from reveal. Incoming text accumulates in an ordered backlog, and
//! a time-paced proportional controller drips it out on each frame: the rate rises with the
//! backlog so the reveal never falls far behind a fast model, yet a lone burst is spread over
//! several frames. The elapsed time credited to one step is clamped, so an idle gap cannot bank
//! budget that would dump the next burst at once.
//!
//! Reply text and thinking text queue as ordered segments of one stream and share the controller,
//! so both reveal strictly in arrival order.
//!
//! Lifted from an upstream Rust terminal UI's `stream_buffer.rs` at `2a9e7f6`. The rates are the
//! caller's (`chat.revealBaseCps`, `chat.revealBacklogGain`, `chat.revealMaxCps`, `chat.revealMaxStepMs`); the upstream's jitter
//! recorder, memory profile and reasoning-close markers are not taken, because the chat ends a
//! thinking block by the kind of the next chunk, not by a marker.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Which part of a reply a chunk belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamKind {
    Text,
    Reasoning,
}

/// A revealed piece of the stream, in arrival order: reply text or thinking text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamOp {
    Text(String),
    Reasoning(String),
}

/// One queued chunk of the backlog.
#[derive(Debug)]
struct Chunk {
    kind: StreamKind,
    text: String,
}

/// Accumulates streamed text and reveals it at a paced rate, keeping the arrival order of reply
/// text and thinking text.
#[derive(Debug)]
pub struct StreamBuffer {
    queue: VecDeque<Chunk>,
    /// Total characters across the queued chunks.
    backlog_chars: usize,
    last_reveal: Instant,
    /// Fractional reveal budget carried between steps, so a slow rate still makes progress
    /// instead of rounding down to zero forever.
    carry: f64,
    /// The ceiling's own budget. Kept apart from `carry` so a large proportional backlog cannot
    /// pass the wall-clock cap when many deltas arrive between frames.
    ceiling_carry: f64,
    base_cps: f64,
    backlog_gain: f64,
    max_cps: f64,
    /// Maximum elapsed time credited to a single reveal step. Without this, a long idle gap before
    /// the first or next burst would bank a huge budget and dump the whole burst at once,
    /// reintroducing the choppiness the buffer removes.
    max_reveal_step: Duration,
}

impl StreamBuffer {
    /// An empty buffer. `base_cps` is the rate with nothing buffered, `backlog_gain` the rate added
    /// per buffered character, `max_cps` the ceiling, all in characters per second, and
    /// `max_reveal_step` the most elapsed time one reveal step credits.
    pub fn new(base_cps: f64, backlog_gain: f64, max_cps: f64, max_reveal_step: Duration) -> Self {
        Self {
            queue: VecDeque::new(),
            backlog_chars: 0,
            last_reveal: Instant::now(),
            carry: 0.0,
            ceiling_carry: 0.0,
            base_cps,
            backlog_gain,
            max_cps,
            max_reveal_step,
        }
    }

    /// Queues reply text and returns what is due now.
    pub fn push_text(&mut self, text: &str) -> Vec<StreamOp> {
        self.push(StreamKind::Text, text)
    }

    /// Queues thinking text and returns what is due now.
    pub fn push_reasoning(&mut self, text: &str) -> Vec<StreamOp> {
        self.push(StreamKind::Reasoning, text)
    }

    /// Returns the whole backlog in order, for a message end, an interrupt or any other event that
    /// must come after every queued character.
    pub fn flush(&mut self) -> Vec<StreamOp> {
        self.carry = 0.0;
        self.ceiling_carry = 0.0;
        self.last_reveal = Instant::now();
        self.drain(self.backlog_chars)
    }

    /// Reveals one paced frame of the backlog. The frame tick calls it, so the backlog drains
    /// smoothly even when no delta arrived this frame.
    pub fn flush_smooth_frame(&mut self) -> Vec<StreamOp> {
        self.reveal_now(Instant::now())
    }

    /// Whether nothing is queued.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Drops the backlog without revealing it.
    pub fn clear(&mut self) {
        self.queue.clear();
        self.backlog_chars = 0;
        self.carry = 0.0;
        self.ceiling_carry = 0.0;
        self.last_reveal = Instant::now();
    }

    fn push(&mut self, kind: StreamKind, text: &str) -> Vec<StreamOp> {
        if !text.is_empty() {
            self.push_chunk(kind, text);
        }
        self.reveal_now(Instant::now())
    }

    /// Appends a chunk, merging it into the previous one of the same kind so the queue stays
    /// short under token-sized deltas.
    fn push_chunk(&mut self, kind: StreamKind, text: &str) {
        self.backlog_chars += text.chars().count();
        if let Some(last) = self.queue.back_mut()
            && last.kind == kind
        {
            last.text.push_str(text);
            return;
        }
        self.queue.push_back(Chunk {
            kind,
            text: text.to_owned(),
        });
    }

    /// Proportional, time-paced reveal. Advances the budget by the clamped elapsed time times a
    /// backlog-scaled rate, then drains that many characters.
    fn reveal_now(&mut self, now: Instant) -> Vec<StreamOp> {
        if self.backlog_chars == 0 {
            // Nothing buffered: reset so an idle gap cannot bank reveal budget.
            self.carry = 0.0;
            self.ceiling_carry = 0.0;
            self.last_reveal = now;
            return Vec::new();
        }
        let elapsed = now.saturating_duration_since(self.last_reveal);
        // `0` is no cap: clamping to a zero step would stall the reveal until flush.
        let dt = if self.max_reveal_step.is_zero() {
            elapsed
        } else {
            elapsed.min(self.max_reveal_step)
        }
        .as_secs_f64();
        self.last_reveal = now;
        let cps = self.base_cps + self.backlog_chars as f64 * self.backlog_gain;
        self.carry += dt * cps;
        // Unused ceiling from earlier steps is not banked: only a fraction of a character carries over.
        self.ceiling_carry = self.ceiling_carry.min(1.0) + dt * self.max_cps;
        // The controller catches up aggressively, but it must never turn one burst into a wall of
        // text. The separate ceiling bucket bounds each step by the same wall-clock rate at any
        // frame cadence, and repeated calls with no elapsed time cannot mint free characters.
        let reveal = (self.carry.floor() as usize)
            .min(self.ceiling_carry.floor() as usize)
            .min(self.backlog_chars);
        if reveal == 0 {
            return Vec::new();
        }
        self.carry -= reveal as f64;
        self.ceiling_carry -= reveal as f64;
        self.drain(reveal)
    }

    /// Takes up to `char_count` characters from the front of the queue, on UTF-8 boundaries.
    fn drain(&mut self, mut char_count: usize) -> Vec<StreamOp> {
        let mut ops = Vec::new();
        while char_count > 0
            && let Some(front) = self.queue.front_mut()
        {
            let kind = front.kind;
            let available = front.text.chars().count();
            let take = char_count.min(available);
            let text = if take == available {
                self.queue
                    .pop_front()
                    .map(|chunk| chunk.text)
                    .unwrap_or_default()
            } else {
                let end = front
                    .text
                    .char_indices()
                    .nth(take)
                    .map_or(front.text.len(), |(index, _)| index);
                let head = front.text[..end].to_owned();
                front.text.replace_range(..end, "");
                head
            };
            char_count -= take;
            self.backlog_chars -= take;
            ops.push(match kind {
                StreamKind::Text => StreamOp::Text(text),
                StreamKind::Reasoning => StreamOp::Reasoning(text),
            });
        }
        ops
    }
}

