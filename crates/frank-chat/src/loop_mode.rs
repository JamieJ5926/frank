//! `/loop`: a prompt the idle chat sends again on a fixed interval until `/loop stop`, a run cap or a
//! duration cap ends it.
//!
//! The one loop lives in the chat's idle event loop (`app.rs`), which awaits each run inline, so a
//! run can never overlap another. The schedule is a deadline the idle `select!` waits on, never a
//! timer task, so nothing outlives the chat. A refresh carries the loop to the replacement in its
//! snapshot (`save`, `restore`). A run that outlasts its interval does not queue the
//! ticks it missed: the next deadline is one interval after the run ends.
//!
//! Source: oh-my-pi `packages/coding-agent/src/modes/loop-limit.ts` @ 4a780a40cd, the compound
//! duration token (`90s`, `10m`, `1h30m`) and the run and duration budgets; and
//! `packages/coding-agent/src/slash-commands/builtin-modes.ts` @ 4a780a40cd lines 413-437, the
//! `/loop` command. Reshaped: oh-my-pi toggles a mode that repeats the next prompt after every
//! yield, with `--while`/`--until` shell conditions. Frank takes `/loop <interval> <prompt>`, a
//! timed repeat bounded by settings, and has no shell condition.

use std::time::{Duration, Instant};

use frank_chat_state::refresh::LoopSnapshot;
use frank_config::text::LoopText;
use frank_fmt::text::fill;
use frank_settings::chat::ChatSettings;

use super::commands::entries;

/// A restored run is never due sooner than this. A resumed chat that joins a turn the daemon still
/// runs picks that turn up on its first idle pass, and a run due in that same pass could be taken
/// first and be refused as busy.
const RESUME_SETTLE: Duration = Duration::from_secs(1);

/// The bounds `chat.loop*` set on a loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopLimits {
    min_interval: Duration,
    max_interval: Duration,
    max_runs: u64,
    max_duration: Option<Duration>,
}

impl LoopLimits {
    /// The bounds the settings name. A zero bound counts as one second, and a minimum above the
    /// maximum counts as the maximum, so the two always leave one legal interval.
    pub fn from_settings(chat: &ChatSettings) -> Self {
        let max = chat.loop_max_interval_secs.max(1);
        let min = chat.loop_min_interval_secs.clamp(1, max);
        Self {
            min_interval: Duration::from_secs(min),
            max_interval: Duration::from_secs(max),
            max_runs: chat.loop_max_runs,
            max_duration: (chat.loop_max_duration_secs > 0)
                .then(|| Duration::from_secs(chat.loop_max_duration_secs)),
        }
    }
}

/// What a `/loop` line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Start { every: Duration, prompt: String },
    Stop,
    Status,
}

/// Why a `/loop` line was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The first word is not an interval.
    Interval(String),
    TooShort,
    TooLong,
    PromptMissing,
    PromptIsCommand,
}

/// Reads the rest of a `/loop` line: nothing is the status, `stop` stops, and anything else is
/// `<interval> <prompt>` with the interval inside `limits`.
pub fn parse(rest: &str, limits: &LoopLimits) -> Result<Request, Refusal> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Ok(Request::Status);
    }
    if rest == "stop" {
        return Ok(Request::Stop);
    }
    let (word, prompt) = rest
        .split_once(char::is_whitespace)
        .map_or((rest, ""), |(word, prompt)| (word, prompt.trim()));
    let every = interval(word).ok_or_else(|| Refusal::Interval(word.to_owned()))?;
    if every < limits.min_interval {
        return Err(Refusal::TooShort);
    }
    if every > limits.max_interval {
        return Err(Refusal::TooLong);
    }
    if prompt.is_empty() {
        return Err(Refusal::PromptMissing);
    }
    if entries::parse(prompt).is_some() {
        return Err(Refusal::PromptIsCommand);
    }
    Ok(Request::Start {
        every,
        prompt: prompt.to_owned(),
    })
}

/// One or more `<digits><unit>` pairs with unit `s`, `m` or `h`: `90s`, `5m`, `1h30m`. `None` for
/// anything else, an empty word, a missing unit or a sum that does not fit.
fn interval(word: &str) -> Option<Duration> {
    let mut secs: u64 = 0;
    let mut digits = String::new();
    let mut pairs = 0;
    for ch in word.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        let unit: u64 = match ch.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            _ => return None,
        };
        let amount: u64 = digits.parse().ok()?;
        digits.clear();
        secs = secs.checked_add(amount.checked_mul(unit)?)?;
        pairs += 1;
    }
    (digits.is_empty() && pairs > 0).then(|| Duration::from_secs(secs))
}

/// `1h30m`, `5m`, `45s`: whole seconds as the largest units that fit, in the syntax `/loop` reads.
pub fn format_interval(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (hours, minutes, seconds) = (secs / 3600, secs % 3600 / 60, secs % 60);
    let mut text = String::new();
    for (amount, unit) in [(hours, 'h'), (minutes, 'm'), (seconds, 's')] {
        if amount > 0 {
            text.push_str(&format!("{amount}{unit}"));
        }
    }
    if text.is_empty() {
        text.push_str("0s");
    }
    text
}

/// The text for a refused `/loop` line.
pub fn refusal_text(refusal: &Refusal, limits: &LoopLimits, text: &LoopText) -> String {
    match refusal {
        Refusal::Interval(word) => fill(&text.interval_invalid, &[("word", word)]),
        Refusal::TooShort => fill(
            &text.interval_too_short,
            &[("min", &format_interval(limits.min_interval))],
        ),
        Refusal::TooLong => fill(
            &text.interval_too_long,
            &[("max", &format_interval(limits.max_interval))],
        ),
        Refusal::PromptMissing => text.prompt_missing.clone(),
        Refusal::PromptIsCommand => text.prompt_is_command.clone(),
    }
}

/// Whole milliseconds, saturating.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Why a loop ended on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Runs,
    Duration,
}

/// The one active loop: what it sends, when it sends next, and how far its caps have run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveLoop {
    prompt: String,
    every: Duration,
    next: Instant,
    ends: Option<Instant>,
    max_duration: Option<Duration>,
    max_runs: u64,
    runs: u64,
}

impl ActiveLoop {
    /// A loop whose first run is due at `now`.
    pub fn start(every: Duration, prompt: String, limits: &LoopLimits, now: Instant) -> Self {
        Self {
            prompt,
            every,
            next: now,
            ends: limits.max_duration.map(|cap| now + cap),
            max_duration: limits.max_duration,
            max_runs: limits.max_runs,
            runs: 0,
        }
    }

    pub fn every(&self) -> Duration {
        self.every
    }

    /// What a refresh carries over the exec, with each deadline as wall-clock time: `now` and
    /// `now_ms` are the same moment.
    pub fn save(&self, now: Instant, now_ms: u64) -> LoopSnapshot {
        let at = |deadline: Instant| now_ms + millis(deadline.saturating_duration_since(now));
        LoopSnapshot {
            prompt: self.prompt.clone(),
            every_ms: millis(self.every),
            runs: self.runs,
            next_at_ms: at(self.next),
            max_runs: self.max_runs,
            max_duration_ms: self.max_duration.map(millis),
            ends_at_ms: self.ends.map(at),
        }
    }

    /// The loop `saved` holds, with the caps it started under. A run that fell due while no chat
    /// ran is one run, due after `RESUME_SETTLE`.
    pub fn restore(saved: &LoopSnapshot, now: Instant, now_ms: u64) -> Self {
        let at = |deadline: u64| now + Duration::from_millis(deadline.saturating_sub(now_ms));
        Self {
            prompt: saved.prompt.clone(),
            every: Duration::from_millis(saved.every_ms),
            next: at(saved.next_at_ms).max(now + RESUME_SETTLE),
            ends: saved.ends_at_ms.map(at),
            max_duration: saved.max_duration_ms.map(Duration::from_millis),
            max_runs: saved.max_runs,
            runs: saved.runs,
        }
    }

    /// When the idle loop wakes for this loop: the next run, or the duration cap if that comes first.
    pub fn deadline(&self) -> Instant {
        self.ends.map_or(self.next, |ends| self.next.min(ends))
    }

    /// Takes the run due at `now`: counts it and returns the prompt to send. A loop past a cap
    /// returns why it ended instead.
    pub fn fire(&mut self, now: Instant) -> Result<String, Ended> {
        if let Some(reason) = self.capped(now) {
            return Err(reason);
        }
        self.runs += 1;
        Ok(self.prompt.clone())
    }

    /// Schedules the next run one interval after `now`, the moment the last run ended, so a run that
    /// outlasted its interval leaves no missed tick behind. A loop that reached a cap returns why.
    pub fn settle(&mut self, now: Instant) -> Option<Ended> {
        if let Some(reason) = self.capped(now) {
            return Some(reason);
        }
        self.next = now + self.every;
        None
    }

    fn capped(&self, now: Instant) -> Option<Ended> {
        if self.ends.is_some_and(|ends| now >= ends) {
            return Some(Ended::Duration);
        }
        (self.max_runs > 0 && self.runs >= self.max_runs).then_some(Ended::Runs)
    }

    /// The footer segment's text.
    pub fn label(&self, text: &LoopText) -> String {
        let every = format_interval(self.every);
        let runs = self.runs.to_string();
        if self.max_runs > 0 {
            fill(
                &text.footer_label,
                &[
                    ("every", &every),
                    ("runs", &runs),
                    ("max", &self.max_runs.to_string()),
                ],
            )
        } else {
            fill(
                &text.footer_label_uncapped,
                &[("every", &every), ("runs", &runs)],
            )
        }
    }

    /// The `/loop` status notice at `now`.
    pub fn status(&self, text: &LoopText, now: Instant) -> String {
        let wait = self.deadline().saturating_duration_since(now);
        let next = Duration::from_secs(wait.as_secs() + u64::from(wait.subsec_nanos() > 0));
        fill(
            &text.status_notice,
            &[
                ("every", &format_interval(self.every)),
                ("runs", &self.runs.to_string()),
                ("next", &format_interval(next)),
                ("prompt", &self.prompt),
            ],
        )
    }

    /// The notice for a loop that ended on its own.
    pub fn ended_text(&self, ended: Ended, text: &LoopText) -> String {
        match ended {
            Ended::Runs => fill(
                &text.ended_runs_notice,
                &[("max", &self.max_runs.to_string())],
            ),
            Ended::Duration => fill(
                &text.ended_duration_notice,
                &[(
                    "duration",
                    &format_interval(self.max_duration.unwrap_or_default()),
                )],
            ),
        }
    }

    /// The notice for a loop `/loop stop` ended.
    pub fn stopped_text(&self, text: &LoopText) -> String {
        fill(&text.stopped_notice, &[("runs", &self.runs.to_string())])
    }
}
