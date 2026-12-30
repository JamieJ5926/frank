//! Cuts off a model stuck repeating itself, in thinking or in visible text, and hands the
//! attempt back as a retryable empty reply so the agent loop re-samples it.
//!
//! Detects an exact-suffix repeat (a Z-array), a near-duplicate trigram cluster, and a
//! progress-lexicon stall, and wires them into the stream. The numbers below are the defaults; each
//! one is also a `loop.*` setting, and a missing setting falls back to it.

use std::collections::HashSet;

use regex::Regex;
use serde::Deserialize;

use crate::retry::ProviderError;
use frank_types::{
    AssistantContent, AssistantMessage, AssistantMessageEvent, FailureCode, StopReason,
};

/// Lead phrase of the message a cut-off attempt carries. The message also says `stream stall`,
/// which is the wording the retry path already treats as transient.
pub const LOOP_ERROR_MARKER: &str = "Thinking loop detected";

const EXACT_TAIL_WINDOW: usize = 4096;
const EXACT_MAX_UNIT: usize = 1024;
const EXACT_CHECK_STRIDE: usize = 128;
const EXACT_SHORT_MAX_UNIT: usize = 60;
const EXACT_SHORT_MIN_REPEATED_CHARS: usize = 180;
const EXACT_LONG_MIN_REPEATED_CHARS: usize = 1024;
const SEGMENT_CHAR_CAP: usize = 700;
const SEGMENT_MIN_NORM_CHARS: usize = 60;
const SEGMENT_WINDOW: usize = 16;
const SEGMENT_SIMILARITY: f64 = 0.8;
const SEGMENT_MIN_COUNT: usize = 8;
const SEGMENT_MIN_CLUSTER: usize = 4;
const LEX_NOVELTY_WINDOW: usize = 8;
const LEX_STALL_NOVELTY_FLOOR: f64 = 0.2;
const LEX_STALL_MIN_RUN: usize = 8;

/// How much of the guard runs on one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopGuardLevel {
    /// Nothing is watched.
    Off,
    /// Exact suffix cycles only.
    #[default]
    Exact,
    /// Exact cycles plus the near-duplicate and progress-lexicon heuristics.
    Semantic,
}

/// One attempt's guard, built from the `loop.*` settings and the model's catalog level.
#[derive(Debug, Clone, PartialEq)]
pub struct LoopGuardConfig {
    pub level: LoopGuardLevel,
    pub tail_window: usize,
    pub max_unit: usize,
    pub check_stride: usize,
    pub short_max_unit: usize,
    pub short_min_repeated_chars: usize,
    pub long_min_repeated_chars: usize,
    pub segment_char_cap: usize,
    pub segment_min_norm_chars: usize,
    pub segment_window: usize,
    pub segment_similarity: f64,
    pub segment_min_count: usize,
    pub segment_min_cluster: usize,
    pub lex_novelty_window: usize,
    pub lex_stall_novelty_floor: f64,
    pub lex_stall_min_run: usize,
    /// Most attempts one turn gets when a loop keeps cutting it off, the first try counted, before
    /// the loop fails the turn closed with the loop message.
    pub max_attempts: u32,
}

impl Default for LoopGuardConfig {
    fn default() -> Self {
        Self {
            level: LoopGuardLevel::Exact,
            tail_window: EXACT_TAIL_WINDOW,
            max_unit: EXACT_MAX_UNIT,
            check_stride: EXACT_CHECK_STRIDE,
            short_max_unit: EXACT_SHORT_MAX_UNIT,
            short_min_repeated_chars: EXACT_SHORT_MIN_REPEATED_CHARS,
            long_min_repeated_chars: EXACT_LONG_MIN_REPEATED_CHARS,
            segment_char_cap: SEGMENT_CHAR_CAP,
            segment_min_norm_chars: SEGMENT_MIN_NORM_CHARS,
            segment_window: SEGMENT_WINDOW,
            segment_similarity: SEGMENT_SIMILARITY,
            segment_min_count: SEGMENT_MIN_COUNT,
            segment_min_cluster: SEGMENT_MIN_CLUSTER,
            lex_novelty_window: LEX_NOVELTY_WINDOW,
            lex_stall_novelty_floor: LEX_STALL_NOVELTY_FLOOR,
            lex_stall_min_run: LEX_STALL_MIN_RUN,
            max_attempts: 3,
        }
    }
}

impl LoopGuardConfig {
    /// The catalog level default: an `anthropic-messages` row is off, because
    /// Claude's summarized thinking repeats one status line, and every other row is exact.
    pub fn for_model(api: &str, provider: &str, level: Option<LoopGuardLevel>) -> Self {
        Self {
            level: level.unwrap_or(if api == "anthropic-messages" || provider == "anthropic" {
                LoopGuardLevel::Off
            } else {
                LoopGuardLevel::Exact
            }),
            ..Self::default()
        }
    }
}

/// What feeding one stream event did.
#[derive(Debug, PartialEq, Eq)]
pub enum Feed {
    Continue,
    /// The stream is a loop. `reason` names which shape tripped.
    Loop {
        reason: String,
    },
}

/// The two detectors one attempt runs, and which of them is still watching.
///
/// The thinking detector starts armed and latches off the moment visible answer text arrives. The
/// text detector starts armed and disarms at the first tool-call event. A thinking block that
/// opens again after a tool call re-arms thinking, because Grok keeps reasoning after its first
/// tool call. `text_start` does not latch anything: a provider emits it for an empty item.
pub struct LoopGuard {
    config: LoopGuardConfig,
    thinking: ThinkingLoopDetector,
    text: ThinkingLoopDetector,
    thinking_armed: bool,
    text_armed: bool,
    text_started: bool,
    /// Set by a text delta and consumed by the block's `TextEnd`, which repeats the streamed text.
    text_streamed: bool,
    /// Usage and timing of the attempt that tripped, copied off the last partial the provider sent.
    snapshot: Option<AssistantMessage>,
    /// Milliseconds of the attempt's first content delta, measured from the attempt's own start.
    first_delta_ms: Option<u64>,
}

impl LoopGuard {
    pub fn new(config: LoopGuardConfig) -> Self {
        let semantic = config.level == LoopGuardLevel::Semantic;
        Self {
            thinking: ThinkingLoopDetector::new(config.clone(), semantic),
            text: ThinkingLoopDetector::new(config.clone(), semantic),
            config,
            thinking_armed: true,
            text_armed: true,
            text_started: false,
            text_streamed: false,
            snapshot: None,
            first_delta_ms: None,
        }
    }

    pub fn level(&self) -> LoopGuardLevel {
        self.config.level
    }

    /// Feeds one event. `Off` forwards everything. A hit is reported once; later events still
    /// update the snapshot so the aborted attempt keeps its usage.
    pub fn feed(&mut self, event: &AssistantMessageEvent, elapsed_ms: u64) -> Feed {
        if self.config.level == LoopGuardLevel::Off {
            return Feed::Continue;
        }
        match event {
            AssistantMessageEvent::Start { partial }
            | AssistantMessageEvent::Done {
                message: partial, ..
            } => {
                self.note_attempt(partial);
            }
            _ => {}
        }
        let mut detail = None;
        match event {
            AssistantMessageEvent::ThinkingDelta { delta, .. } => {
                self.note_delta(elapsed_ms);
                if !self.text_started {
                    self.thinking_armed = true;
                }
                if self.thinking_armed {
                    detail = self.thinking.push(delta);
                }
            }
            AssistantMessageEvent::ThinkingEnd { .. } => {
                if self.thinking_armed {
                    detail = self.thinking.flush();
                }
            }
            AssistantMessageEvent::TextStart { .. } => {}
            AssistantMessageEvent::TextDelta { delta, .. } => {
                self.note_delta(elapsed_ms);
                if !delta.is_empty() {
                    self.thinking_armed = false;
                    self.text_started = true;
                    self.text_streamed = true;
                }
                if self.text_armed {
                    detail = self.text.push(delta);
                }
            }
            AssistantMessageEvent::TextEnd { content, .. } => {
                // The deltas already fed the detector and this closing text repeats them, so a streamed
                // block only ends the detector's window. A block sent whole, with no deltas, is scanned here.
                let streamed = std::mem::take(&mut self.text_streamed);
                if content.is_empty() {
                    return Feed::Continue;
                }
                self.note_delta(elapsed_ms);
                self.thinking_armed = false;
                self.text_started = true;
                if self.text_armed {
                    detail = if streamed {
                        self.text.flush()
                    } else {
                        self.text.push(content).or_else(|| self.text.flush())
                    };
                }
            }
            AssistantMessageEvent::ToolcallStart { .. }
            | AssistantMessageEvent::ToolcallDelta { .. } => {
                self.note_delta(elapsed_ms);
                self.text_armed = false;
            }
            AssistantMessageEvent::Done { .. } => {
                if self.thinking_armed {
                    detail = self.thinking.flush();
                }
                if detail.is_none() && self.text_armed {
                    detail = self.text.flush();
                }
            }
            _ => {}
        }
        match detail {
            Some(reason) => Feed::Loop { reason },
            None => Feed::Continue,
        }
    }

    /// The retryable error the loop hands back for a cut-off attempt: empty content, so the retry
    /// path re-samples the turn instead of continuing from the repeated text, and the usage and
    /// timing of the attempt that tripped.
    pub fn abort(
        &self,
        reason: &str,
        api: &str,
        provider: &str,
        model: &str,
    ) -> (ProviderError, AssistantMessage) {
        let now = frank_types::now_ms();
        let snapshot = self.snapshot.clone();
        let message = AssistantMessage {
            content: Vec::new(),
            api: api.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            response_model: snapshot
                .as_ref()
                .and_then(|reply| reply.response_model.clone()),
            response_id: snapshot
                .as_ref()
                .and_then(|reply| reply.response_id.clone()),
            usage: snapshot
                .as_ref()
                .map(|reply| reply.usage.clone())
                .unwrap_or_default(),
            stop_reason: StopReason::Error,
            error_message: Some(loop_message(reason)),
            timestamp: snapshot
                .as_ref()
                .map(|reply| reply.timestamp)
                .unwrap_or(now),
            duration_ms: snapshot
                .as_ref()
                .and_then(|reply| reply.duration_ms)
                .or_else(|| {
                    snapshot
                        .as_ref()
                        .map(|reply| now.saturating_sub(reply.timestamp))
                })
                .or(self.first_delta_ms),
            thinking_level: None,
            web_sources: Vec::new(),
            paused_blocks: snapshot
                .as_ref()
                .map(|reply| reply.paused_blocks.clone())
                .unwrap_or_default(),
            replay_key: None,
        };
        let error = ProviderError {
            code: FailureCode::EmptyResponse,
            message: loop_message(reason),
            retry_after: None,
            no_retry: false,
        };
        (error, message)
    }

    fn note_attempt(&mut self, partial: &AssistantMessage) {
        let restarted = self
            .snapshot
            .as_ref()
            .is_some_and(|previous| previous.timestamp != partial.timestamp);
        if restarted {
            self.first_delta_ms = None;
            self.text_streamed = false;
        }
        self.snapshot = Some(partial.clone());
    }

    fn note_delta(&mut self, elapsed_ms: u64) {
        if self.first_delta_ms.is_none() {
            self.first_delta_ms = Some(elapsed_ms);
        }
    }
}

/// The text a cut-off attempt and its retry error share. It names the loop and calls it a stream
/// stall, which is what the retry classifier matches.
pub fn loop_message(reason: &str) -> String {
    format!(
        "{LOOP_ERROR_MARKER}: the model repeated near-identical content ({reason}). Treating as a stream stall and retrying."
    )
}

/// One stream's detector. `push` returns a reason the first time a loop shape is recognized.
pub struct ThinkingLoopDetector {
    config: LoopGuardConfig,
    semantic: bool,
    tail: String,
    scanned: usize,
    pending: String,
    window: Vec<HashSet<String>>,
    count: usize,
    word_window: Vec<HashSet<String>>,
    stall_run: usize,
    anchor_window: Vec<HashSet<String>>,
}

impl ThinkingLoopDetector {
    /// A detector with `semantic` heuristics on or off, for a caller that drives it directly.
    pub fn open(config: LoopGuardConfig, semantic: bool) -> Self {
        Self::new(config, semantic)
    }

    fn new(config: LoopGuardConfig, semantic: bool) -> Self {
        Self {
            config,
            semantic,
            tail: String::new(),
            scanned: 0,
            pending: String::new(),
            window: Vec::new(),
            count: 0,
            word_window: Vec::new(),
            stall_run: 0,
            anchor_window: Vec::new(),
        }
    }

    /// Feeds one delta. An empty delta changes nothing.
    pub fn push(&mut self, delta: &str) -> Option<String> {
        if delta.is_empty() {
            return None;
        }
        self.tail.push_str(delta);
        if self.tail.chars().count() > self.config.tail_window {
            let keep = self.tail.chars().count() - self.config.tail_window;
            let cut: usize = self.tail.chars().take(keep).map(char::len_utf8).sum();
            self.tail.drain(..cut);
        }
        self.scanned += delta.chars().count();
        if self.scanned >= self.config.check_stride
            || delta.chars().count() >= self.config.check_stride
        {
            self.scanned = 0;
            if let Some(reason) = self.exact() {
                return Some(reason);
            }
        }
        if !self.semantic {
            return None;
        }
        self.pending.push_str(delta);
        self.drain(false)
    }

    /// Checks the tail once more and consumes the unterminated trailing paragraph.
    pub fn flush(&mut self) -> Option<String> {
        if let Some(reason) = self.exact() {
            return Some(reason);
        }
        if !self.semantic || self.pending.is_empty() {
            return None;
        }
        self.drain(true)
    }

    fn exact(&self) -> Option<String> {
        detect_exact_suffix_cycle(&self.tail, &self.config).map(|(unit, times)| {
            format!("repeated an exact {unit}-character cycle {times}× back-to-back")
        })
    }

    /// Splits `pending` on blank lines, and on the char cap when `finish` forces the tail out.
    fn drain(&mut self, finish: bool) -> Option<String> {
        loop {
            let raw = match next_segment(&self.pending, self.config.segment_char_cap, finish) {
                Some((raw, rest)) => {
                    self.pending = rest;
                    raw
                }
                None => return None,
            };
            let mut rest = raw.as_str();
            while !rest.is_empty() {
                let (chunk, after) = split_at_chars(rest, self.config.segment_char_cap);
                rest = after;
                if let Some(reason) = self.consume_segment(chunk) {
                    return Some(reason);
                }
            }
            if finish && self.pending.is_empty() {
                return None;
            }
        }
    }

    fn consume_segment(&mut self, raw: &str) -> Option<String> {
        let segment = strip_code_and_titles(raw);
        let normalized = normalize_segment(&segment);
        if normalized.chars().count() < self.config.segment_min_norm_chars {
            return None;
        }
        let fingerprint = trigram_shingles(&normalized);
        let mut cluster = 1usize;
        for previous in &self.window {
            if jaccard(&fingerprint, previous) >= self.config.segment_similarity {
                cluster += 1;
            }
        }
        let words: HashSet<String> = normalized
            .split(' ')
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect();
        let mut prior = HashSet::new();
        for set in &self.word_window {
            prior.extend(set.iter().cloned());
        }
        let unseen = words.iter().filter(|word| !prior.contains(*word)).count();
        let novelty = if prior.is_empty() {
            1.0
        } else {
            unseen as f64 / words.len() as f64
        };
        let anchors = concrete_anchors(&segment);
        let new_anchor = anchors
            .iter()
            .any(|anchor| self.anchor_window.iter().all(|seen| !seen.contains(anchor)));
        if novelty <= self.config.lex_stall_novelty_floor && !new_anchor {
            self.stall_run += 1;
        } else {
            self.stall_run = 0;
        }
        push_capped(&mut self.window, fingerprint, self.config.segment_window);
        push_capped(&mut self.word_window, words, self.config.lex_novelty_window);
        push_capped(
            &mut self.anchor_window,
            anchors,
            self.config.lex_novelty_window,
        );
        self.count += 1;
        if self.count >= self.config.segment_min_count {
            if cluster >= self.config.segment_min_cluster {
                return Some(format!(
                    "{cluster} near-identical segments within the last {}",
                    self.config.segment_window
                ));
            }
            if self.stall_run >= self.config.lex_stall_min_run {
                return Some(format!(
                    "{} low-information segments recycling recent wording",
                    self.stall_run
                ));
            }
        }
        None
    }
}

fn push_capped<T>(window: &mut Vec<T>, item: T, cap: usize) {
    window.push(item);
    if window.len() > cap {
        window.remove(0);
    }
}

/// The next complete segment of `pending`: up to the first blank line, else the first `cap`
/// characters once the buffer outgrows it, else the whole buffer when `finish` is set.
fn next_segment(pending: &str, cap: usize, finish: bool) -> Option<(String, String)> {
    if let Some(range) = blank_line(pending) {
        let raw = pending[..range.start].to_owned();
        let rest = pending[range.end..].to_owned();
        return Some((raw, rest));
    }
    let chars = pending.chars().count();
    if chars > cap {
        let (raw, rest) = split_at_chars(pending, cap);
        return Some((raw.to_owned(), rest.to_owned()));
    }
    if finish && !pending.is_empty() {
        return Some((pending.to_owned(), String::new()));
    }
    None
}

/// The byte range of the first `\n` followed by whitespace and another `\n`.
fn blank_line(text: &str) -> Option<std::ops::Range<usize>> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            let mut cursor = index + 1;
            while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t' | b'\r') {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'\n' {
                return Some(index..cursor + 1);
            }
        }
        index += 1;
    }
    None
}

/// The first `chars` characters of `text`, and the rest.
fn split_at_chars(text: &str, chars: usize) -> (&str, &str) {
    match text.char_indices().nth(chars) {
        Some((byte, _)) => text.split_at(byte),
        None => (text, ""),
    }
}

/// Drops code-shaped lines, markdown headings and whole-line bold before a segment is judged, so a
/// summarizer's changing titles cannot hide a loop or invent one.
fn strip_code_and_titles(raw: &str) -> String {
    raw.lines()
        .filter(|line| !code_line(line) && !heading_line(line) && !bold_line(line))
        .collect::<Vec<_>>()
        .join("\n")
}

fn heading_line(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let hashes = trimmed.chars().take_while(|char| *char == '#').count();
    (1..=6).contains(&hashes) && trimmed.chars().nth(hashes) == Some(' ')
}

fn bold_line(line: &str) -> bool {
    let trimmed = line.trim();
    let open = trimmed.chars().take_while(|char| *char == '*').count();
    let close = trimmed
        .chars()
        .rev()
        .take_while(|char| *char == '*')
        .count();
    (2..=3).contains(&open) && open == close && trimmed.len() > open + close
}

/// A fence marker, an indented line that is not a nested list item, or a line ending in a block,
/// statement or markup delimiter. Judged per line, because a thought summary often ends inside an
/// unclosed fence and tracking fences would hide every paragraph after it.
fn code_line(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    if trimmed.starts_with("```") {
        return true;
    }
    let indent = line.len() - trimmed.len();
    let indented = line.starts_with('\t') || indent >= 2;
    if indented && !list_item(trimmed) && !trimmed.is_empty() {
        return true;
    }
    trimmed
        .chars()
        .rev()
        .find(|char| !matches!(char, ' ' | '\t'))
        .is_some_and(|char| matches!(char, '{' | '}' | '[' | ']' | '(' | ';' | ',' | '>'))
}

fn list_item(trimmed: &str) -> bool {
    let mut chars = trimmed.chars();
    match chars.next() {
        Some('-' | '*' | '+') => chars.next() == Some(' ') || chars.next().is_none(),
        Some(digit) if digit.is_ascii_digit() => {
            let rest: String = chars.collect();
            let marker = rest.trim_start_matches(|char: char| char.is_ascii_digit());
            marker.starts_with(") ") || marker.starts_with(". ")
        }
        _ => false,
    }
}

fn normalize_segment(segment: &str) -> String {
    let mut spaced = String::new();
    let mut rest = segment;
    while let Some(open) = rest.find('`') {
        spaced.push_str(&rest[..open].to_lowercase());
        rest = &rest[open + 1..];
        match rest.find('`') {
            Some(close) => {
                spaced.push(' ');
                spaced.push_str(&rest[..close].to_lowercase());
                spaced.push(' ');
                rest = &rest[close + 1..];
            }
            None => {
                spaced.push('`');
                break;
            }
        }
    }
    spaced.push_str(&rest.to_lowercase());
    spaced
        .split(|char: char| !char.is_ascii_alphanumeric())
        .filter(|token| token.contains(|char: char| char.is_ascii_alphabetic()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn trigram_shingles(normalized: &str) -> HashSet<String> {
    let words: Vec<&str> = normalized
        .split(' ')
        .filter(|word| !word.is_empty())
        .collect();
    if words.len() < 3 {
        return if words.is_empty() {
            HashSet::new()
        } else {
            HashSet::from([words.join(" ")])
        };
    }
    words.windows(3).map(|three| three.join(" ")).collect()
}

fn jaccard(left: &HashSet<String>, right: &HashSet<String>) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let (small, large) = if left.len() < right.len() {
        (left, right)
    } else {
        (right, left)
    };
    let intersection = small.iter().filter(|item| large.contains(*item)).count();
    intersection as f64 / (left.len() + right.len() - intersection) as f64
}

fn concrete_anchors(segment: &str) -> HashSet<String> {
    static ANCHOR: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"`[^`]+`|\b\w{2,}\.[a-zA-Z]\w{0,4}\b|[\w-]+(?:/[\w-]+){2,}|\b\w+_\w+\b|\b[a-z]+[A-Z]\w*\b|\b[A-Z][a-z]+[A-Z]\w*\b")
            .expect("the anchor pattern compiles")
    });
    ANCHOR
        .find_iter(segment)
        .map(|found| found.as_str().replace('`', "").to_lowercase())
        .collect()
}

/// An exact cycle at the end of `text`: the unit length and how many times it repeated.
fn detect_exact_suffix_cycle(text: &str, config: &LoopGuardConfig) -> Option<(usize, usize)> {
    let codes: Vec<u32> = text.chars().map(|char| char as u32).collect();
    let n = codes.len();
    if n < config.short_min_repeated_chars {
        return None;
    }
    let last = n - 1;
    let max_unit = config.max_unit.min(n / 3);
    let mut z = vec![0usize; max_unit + 1];
    let mut left = 0usize;
    let mut right = 0usize;
    for i in 1..=max_unit {
        let mut zi = if i <= right {
            (right - i + 1).min(z[i - left])
        } else {
            0
        };
        while i + zi < n && codes[last - zi] == codes[last - i - zi] {
            zi += 1;
        }
        z[i] = zi;
        if i + zi - 1 > right {
            left = i;
            right = i + zi - 1;
        }
    }
    for len in 2..=max_unit {
        let count = 1 + z[len] / len;
        let min_count = if len <= config.short_max_unit { 4 } else { 3 };
        if count < min_count {
            continue;
        }
        let unit = &codes[n - len..];
        if unit_has_letter_or_emoji(unit) {
            let spans_line = unit.contains(&u32::from(b'\n'));
            let min_chars = if len <= config.short_max_unit && !spans_line {
                config.short_min_repeated_chars
            } else {
                config.long_min_repeated_chars
            };
            if len * count >= min_chars {
                return Some((len, count));
            }
            continue;
        }
        if unit.iter().all(|code| code_is_digit_or_space(*code)) {
            continue;
        }
        if len * count >= config.long_min_repeated_chars {
            return Some((len, count));
        }
    }
    None
}

fn unit_has_letter_or_emoji(unit: &[u32]) -> bool {
    unit.iter().any(|code| {
        char::from_u32(*code).is_some_and(|char| char.is_alphabetic() || is_pictographic(char))
    })
}

/// Unicode `Extended_Pictographic`, which the letter-or-emoji gate matches. The
/// check mark U+2713 is a dingbat and is not in it, so a check-mark run takes the punctuation path.
fn is_pictographic(char: char) -> bool {
    matches!(char as u32,
        0x00A9 | 0x00AE | 0x203C | 0x2049 | 0x2122 | 0x2139
        | 0x2194..=0x2199 | 0x21A9 | 0x21AA | 0x231A | 0x231B | 0x2328
        | 0x23CF | 0x23E9..=0x23F3 | 0x23F8..=0x23FA | 0x24C2
        | 0x25AA | 0x25AB | 0x25B6 | 0x25C0 | 0x25FB..=0x25FE
        | 0x2600..=0x2604 | 0x260E | 0x2611 | 0x2614 | 0x2615 | 0x2618
        | 0x261D | 0x2620 | 0x2622 | 0x2623 | 0x2626 | 0x262A | 0x262E
        | 0x262F | 0x2638..=0x263A | 0x2640 | 0x2642 | 0x2648..=0x2653
        | 0x265F | 0x2660 | 0x2663 | 0x2665 | 0x2666 | 0x2668 | 0x267B
        | 0x267E | 0x267F | 0x2692..=0x2697 | 0x2699 | 0x269B | 0x269C
        | 0x26A0 | 0x26A1 | 0x26A7 | 0x26AA | 0x26AB | 0x26B0 | 0x26B1
        | 0x26BD | 0x26BE | 0x26C4 | 0x26C5 | 0x26C8 | 0x26CE | 0x26CF
        | 0x26D1 | 0x26D3 | 0x26D4 | 0x26E9 | 0x26EA | 0x26F0..=0x26F5
        | 0x26F7..=0x26FA | 0x26FD | 0x2702 | 0x2705 | 0x2708..=0x270D
        | 0x270F | 0x2712 | 0x2714 | 0x2716 | 0x271D | 0x2721 | 0x2728
        | 0x2733 | 0x2734 | 0x2744 | 0x2747 | 0x274C | 0x274E
        | 0x2753..=0x2755 | 0x2757 | 0x2763 | 0x2764 | 0x2795..=0x2797
        | 0x27A1 | 0x27B0 | 0x27BF | 0x2934 | 0x2935 | 0x2B05..=0x2B07
        | 0x2B1B | 0x2B1C | 0x2B50 | 0x2B55 | 0x3030 | 0x303D | 0x3297
        | 0x3299 | 0x1F000..=0x1FAFF
    )
}

fn code_is_digit_or_space(code: u32) -> bool {
    char::from_u32(code).is_some_and(|char| char.is_numeric() || char.is_whitespace())
}

/// The content blocks of `reply` with the text emptied, so a caller can stream one block as deltas.
pub fn text_of(block: &AssistantContent) -> Option<&str> {
    match block {
        AssistantContent::Text(text) => Some(&text.text),
        AssistantContent::Thinking(thinking) => Some(&thinking.thinking),
        AssistantContent::ToolCall(_) => None,
    }
}
