//! Emacs-style kill ring, ported from the TypeScript terminal UI `packages/tui/src/kill-ring.ts`
//! at `746d995`.
//!
//! Killed text accumulates as entries. Consecutive kills merge into one entry
//! (prepend for backward deletes, append for forward deletes); yank pastes the
//! newest entry and yank-pop cycles older entries forward.

/// Ring of killed text entries, newest last.
#[derive(Debug, Default, Clone)]
pub struct KillRing {
    ring: Vec<String>,
}

/// Named push options, mirroring the donor's `{ prepend, accumulate }`.
#[derive(Debug, Clone, Copy, Default)]
pub struct KillPush {
    /// Merge into the newest entry instead of pushing a new one.
    pub accumulate: bool,
    /// With `accumulate`, put the text first (backward delete).
    pub prepend: bool,
}

impl KillRing {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add killed text. With `accumulate`, merge into the newest entry instead
    /// of pushing a new one: `prepend` puts the text first (backward delete),
    /// otherwise it goes last (forward delete). Empty text is ignored.
    pub fn push(&mut self, text: &str, prepend: bool, accumulate: bool) {
        self.push_opt(
            text,
            KillPush {
                prepend,
                accumulate,
            },
        )
    }

    /// Named-options form of [`KillRing::push`], mirroring the donor's
    /// `push(text, { prepend, accumulate })`.
    pub fn push_opt(&mut self, text: &str, opts: KillPush) {
        let KillPush {
            prepend,
            accumulate,
        } = opts;
        if text.is_empty() {
            return;
        }
        if accumulate && !self.ring.is_empty() {
            let last = self.ring.pop().unwrap_or_default();
            self.ring.push(if prepend {
                format!("{text}{last}")
            } else {
                format!("{last}{text}")
            });
        } else {
            self.ring.push(text.to_string());
        }
    }

    /// Newest entry, if any.
    pub fn peek(&self) -> Option<&str> {
        self.ring.last().map(String::as_str)
    }

    /// Move the newest entry to the front, cycling yank-pop order.
    pub fn rotate(&mut self) {
        if self.ring.len() > 1 {
            let last = self.ring.pop().unwrap_or_default();
            self.ring.insert(0, last);
        }
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }
}
