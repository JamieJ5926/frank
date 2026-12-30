use frank_types::AssistantMessage;

use super::panel_usage::cache_percent;
use super::session_usage::{UsageTotals, add_call, sum, sum_signed, total_tokens};
use super::thinking::stamp_reasoning;
use super::*;

/// The turn footer's lines, each keyed by the row index its turn closed on. Keys are indexes into
/// the same `Rows`, so every mutator that moves rows moves these keys with them.
#[derive(Debug, Default, Clone)]
pub struct TurnLines(Vec<(usize, TurnLine)>);

impl TurnLines {
    /// Records the line closing the row at `row`, replacing any earlier line for the same row.
    pub(super) fn record(&mut self, row: usize, line: TurnLine) {
        match self.0.binary_search_by_key(&row, |(key, _)| *key) {
            Ok(index) => self.0[index].1 = line,
            Err(index) => self.0.insert(index, (row, line)),
        }
    }

    /// The lines, oldest row first.
    pub fn as_slice(&self) -> &[(usize, TurnLine)] {
        &self.0
    }

    /// Moves every key at or beyond `at` by `delta` rows. A key that lands below `at` belonged to
    /// the row that was removed, so its line goes with it.
    pub(super) fn shift(&mut self, at: usize, delta: isize) {
        self.0.retain_mut(|(key, _)| {
            if *key < at {
                return true;
            }
            let moved = *key as isize + delta;
            if moved < at as isize {
                return false;
            }
            *key = moved as usize;
            true
        });
    }

    /// Drops the lines whose rows are at or beyond `len`.
    pub(super) fn truncate(&mut self, len: usize) {
        self.0.retain(|(key, _)| *key < len);
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    /// Joins another table whose keys are already relative to the same rows.
    pub(super) fn merge(&mut self, mut other: TurnLines) {
        self.0.append(&mut other.0);
        self.0.sort_unstable_by_key(|(key, _)| *key);
    }
}

/// The turn's usage summed so far: the replies since the user prompt, until the reply whose stop
/// reason ends the run. After the close the sum restarts, so the next turn counts only its own.
#[derive(Debug, Clone, Default)]
pub struct TurnSums {
    /// The usage of the turn still open, from its user prompt through every reply so far.
    open: UsageTotals,
    /// The whole session, seeded from its call rows and extended by every call this chat records.
    session: UsageTotals,
    /// The open turn's prompt clock (`HH:MM`) and timestamp, for the turn footer line.
    prompt_time: String,
    prompt_millis: Option<u64>,
}

impl TurnSums {
    /// A turn opened by a user prompt: the previous turn's open sum is dropped, the prompt's clock
    /// and timestamp are kept for the turn footer, and the session total keeps running.
    pub fn begin(&mut self, millis: u64, time: String) {
        self.open = UsageTotals::default();
        self.prompt_time = time;
        self.prompt_millis = Some(millis);
    }

    /// Seeds the session total from the session's call rows, as `session_usage` sums them.
    pub fn seed(&mut self, totals: UsageTotals) {
        self.session = totals;
    }

    /// Sums one reply into the open turn. The session total is fed by the session's call rows
    /// (`add_call` and `seed`), so a reply is counted there once and never twice.
    pub fn add_reply(&mut self, reply: &AssistantMessage) {
        add_usage(&mut self.open, &reply.usage);
    }

    /// Counts a call the runtime recorded in the session, for the session total only.
    pub fn add_call(&mut self, call: &Call) {
        add_call(&mut self.session, call);
    }

    /// The session total and its cache hit share, for the footer's `Σ` segment. `None` until the
    /// session has recorded a call with known counts, and before its first call.
    pub fn session_line(&self, tokens: &TokenFormat<'_>) -> Option<SessionTokens> {
        if self.session.requests == 0 {
            return None;
        }
        let input = self.session.input?;
        let cache_read = self.session.cache_read?;
        let cache_write = self.session.cache_write?;
        let total = total_tokens(&self.session)?;
        Some(SessionTokens {
            total_text: format_tokens(total, tokens),
            cache_percent: cache_percent(input, cache_read, cache_write),
        })
    }

    /// The turn footer line for a closed turn, or `None` when the open sum is empty. `reply_time`
    /// is the reply's own clock, used when the turn had no prompt row before it.
    pub fn close(&mut self, reply: &AssistantMessage, reply_time: &str) -> Option<TurnLine> {
        if self.open.requests == 0 {
            return None;
        }
        let totals = std::mem::take(&mut self.open);
        // The prompt's timestamp to the reply's, rounded to the nearest second: the one figure the
        // live events and the replayed session both carry. `duration_ms` is not added: providers
        // leave it unset, and only the loop guard's synthetic error reply sets it (the agent loop
        // sums it when it merges a continued reply), so adding it would move only those replies.
        // The prompt clock is kept, not taken: a later reply of the same prompt (a continuation
        // with no new user prompt) still measures from that prompt's timestamp and clock. `begin`
        // replaces both when the next user prompt opens a turn.
        let secs = self
            .prompt_millis
            .map(|millis| secs_between(millis, reply.timestamp));
        let time = if self.prompt_time.is_empty() {
            reply_time.to_owned()
        } else {
            self.prompt_time.clone()
        };
        let cache_pct = totals
            .input
            .zip(totals.cache_read)
            .zip(totals.cache_write)
            .and_then(|((input, read), write)| cache_percent(input, read, write));
        Some(TurnLine {
            time,
            model: reply.model.clone(),
            effort: reply.thinking_level.clone(),
            secs,
            tokens: total_tokens(&totals),
            cache_percent: cache_pct,
        })
    }
}

impl ChatState {
    /// The session total and its cache hit share for the footer's `Σ` segment.
    pub(super) fn session_line(&self, tokens: &TokenFormat<'_>) -> Option<SessionTokens> {
        self.turn_sums.session_line(tokens)
    }
}

/// Adds one reply's usage to a total the way `session_usage::add_call` sums a call row: a count
/// stays unknown only until a reply reports it.
fn add_usage(totals: &mut UsageTotals, usage: &frank_types::Usage) {
    totals.requests = totals.requests.saturating_add(1);
    totals.input = sum(totals.input, usage.input);
    totals.output = sum(totals.output, usage.output);
    totals.cache_read = sum(totals.cache_read, usage.cache_read);
    totals.cache_write = sum(totals.cache_write, usage.cache_write);
    totals.cost_nano = sum_signed(totals.cost_nano, usage.cost.total().map(|cost| cost.0));
}

/// Whole seconds from `from_millis` to `to_millis`, rounded to the nearest second.
fn secs_between(from_millis: u64, to_millis: u64) -> u64 {
    ms_secs(to_millis.saturating_sub(from_millis))
}

/// Whole seconds a millisecond count covers, rounded to the nearest second.
fn ms_secs(millis: u64) -> u64 {
    millis.saturating_add(500) / 1000
}

/// Records one finished reply: stamps its reasoning tokens on its last thinking row at or after
/// `from`, sums its usage, and when its stop reason ends the turn records the turn footer line on
/// the reply's last assistant row. `reply_time` is the reply's own clock (`HH:MM`), used when the
/// turn has no prompt.
pub fn record_reply(
    rows: &mut Rows,
    sums: &mut TurnSums,
    reply: &AssistantMessage,
    from: usize,
    reply_time: &str,
) {
    stamp_reasoning(rows, from, reply.usage.reasoning);
    sums.add_reply(reply);
    if !reply.stop_reason.ends_turn() {
        return;
    }
    let Some(line) = sums.close(reply, reply_time) else {
        return;
    };
    // The redesign keys its turn footer to an assistant row (the same index the transcript window
    // sees), so a closing reply with no assistant row of its own draws no footer.
    let Some(row) = (from..rows.len())
        .rev()
        .find(|&row| matches!(rows[row], Entry::Assistant { .. }))
    else {
        return;
    };
    rows.record_turn_line(row, line);
}
