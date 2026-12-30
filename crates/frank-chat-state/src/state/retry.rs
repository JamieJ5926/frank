use super::*;
use frank_tui_chat::approval_row::drop_unbound;
/// The retry waiting on screen: its numbers and the instant its wait ends.
#[derive(Debug)]
pub(super) struct RetryWait {
    attempt: u32,
    max_attempts: u32,
    ends_at: Instant,
}

/// Where a retry stands. `Waiting` draws the countdown row. `Due` is a wait that has elapsed: its
/// row is gone for good, but its attempt stays so a cancel before the reply starts still names it,
/// as pi does while `_retryAttempt` is set (agent-session.ts:1943-1946).
#[derive(Debug)]
pub(super) enum Retry {
    Idle,
    Waiting(RetryWait),
    Due { attempt: u32 },
}

impl ChatState {
    /// Shows the scheduled retry as a row that counts down. A new retry replaces the row of the
    /// previous one, so a retry sequence never stacks rows.
    pub(super) fn set_retry_status(&mut self, attempt: u32, max_attempts: u32, delay_ms: u64) {
        self.retry = Retry::Waiting(RetryWait {
            attempt,
            max_attempts,
            ends_at: Instant::now() + Duration::from_millis(delay_ms),
        });
        self.write_retry_row();
    }

    /// Draws the seconds left, or drops the row once none are left. The row goes for good at
    /// expiry, before any event of the retried request, and the attempt stays recorded as
    /// `Retry::Due` so a later cancel can still name it. It writes only when the text changed.
    /// Returns whether the row or the wait changed.
    fn write_retry_row(&mut self) -> bool {
        let (attempt, max_attempts, left) = match &self.retry {
            Retry::Waiting(wait) => (
                wait.attempt,
                wait.max_attempts,
                wait.ends_at.saturating_duration_since(Instant::now()),
            ),
            Retry::Idle | Retry::Due { .. } => return false,
        };
        if left == Duration::ZERO {
            self.retry = Retry::Due { attempt };
            self.remove_retry_row();
            return true;
        }
        let seconds = left.as_nanos().div_ceil(1_000_000_000);
        let key = key_text(&self.interrupt_key);
        let text = drop_unbound(&self.texts.retry_status, &[("key", &key)])
            .replace("{attempt}", &attempt.to_string())
            .replace("{maxAttempts}", &max_attempts.to_string())
            .replace("{seconds}", &seconds.to_string())
            .replace("{key}", &key);
        if self.retry_row.as_deref() == Some(text.as_str()) {
            return false;
        }
        self.remove_retry_row();
        self.push_row(Entry::Notice(text.clone()));
        self.retry_row = Some(text);
        true
    }

    /// Advances the countdown. The turn loop calls it on each tick and redraws when it returns true.
    pub fn tick_retry(&mut self) -> bool {
        self.write_retry_row()
    }

    /// Whether a retry wait is counting down, which the turn loop's visible-change key reads.
    pub fn retry_waiting(&self) -> bool {
        matches!(self.retry, Retry::Waiting(_))
    }

    /// Cancels the retry and removes its row, whether its wait is still running or has just
    /// elapsed. Returns the number of the retry that waited.
    pub fn cancel_retry(&mut self) -> Option<u32> {
        let attempt = match std::mem::replace(&mut self.retry, Retry::Idle) {
            Retry::Idle => return None,
            Retry::Waiting(wait) => wait.attempt,
            Retry::Due { attempt } => attempt,
        };
        self.remove_retry_row();
        Some(attempt)
    }

    /// Removes the retry row this state drew, wherever it sits. Other rows are left alone.
    fn remove_retry_row(&mut self) {
        let Some(text) = self.retry_row.take() else {
            return;
        };
        if let Some(index) = self
            .entries
            .iter()
            .rposition(|entry| matches!(entry, Entry::Notice(notice) if *notice == text))
        {
            self.remove_row(index);
        }
    }

    /// Ends the retry wait and removes its row, once the retry sequence ends or its reply starts.
    pub(super) fn clear_retry_status(&mut self) {
        self.retry = Retry::Idle;
        self.remove_retry_row();
    }
}
