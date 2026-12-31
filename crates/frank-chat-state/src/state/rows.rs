use std::ops::{Deref, DerefMut};

use super::turn_usage::TurnLines;
use super::*;

/// The transcript's rows, each with the rev the transcript cache keys on. Only the methods here
/// change the length, so the revs stay parallel to the rows. A caller reads the rows through `Deref`
/// to `[Entry]`, which cannot change length.
#[derive(Debug, Default)]
pub struct Rows {
    /// The turn a replay left open, which the live rows after it join.
    pub(super) open_turn: super::turn_fold::TurnOwner,
    /// The round a replay left open, which the live reply after it is drawn under.
    pub(super) open_round: frank_types::handover::RoundRun,
    entries: Vec<Entry>,
    /// The revision of each row, parallel to `entries`. Every change to a row takes a fresh rev from
    /// `REV_SEQ`, so the transcript cache can tell a row changed without comparing it.
    revs: Vec<u64>,
    /// Whether a row that is not a notice has been added since the last `clear`. The startup
    /// wordmark yields to such a row.
    real: bool,
    /// The turn footer lines, keyed by the row index each closes.
    turn_lines: TurnLines,
    /// Each row's turn fold, parallel to `entries`: the rows of a harness turn that classic folds.
    folds: Vec<TurnFold>,
    /// The index of the open harness turn's Opener row, if any.
    opener: Option<usize>,
}

/// The last rev any `Rows` gave out. Process-wide: the transcript cache keeps one slot per row index
/// for the whole thread and matches a slot by rev alone, so two chats in one process (the chat and a
/// lane view) with counters of their own would draw each other's rows.
static REV_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Rows {
    /// A rev no row in this process has held before. The counter starts at zero, so the first rev is one.
    pub(super) fn alloc_rev() -> u64 {
        REV_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    /// The rev of each row, parallel to the rows.
    pub fn revs(&self) -> &[u64] {
        &self.revs
    }

    /// Adds `entry` at the end, with a fresh rev, outside any harness turn.
    pub fn push(&mut self, entry: Entry) {
        self.push_fold(entry, TurnFold::Plain);
    }

    /// Adds `entry` at the end, with a fresh rev and its turn fold.
    pub(super) fn push_fold(&mut self, entry: Entry, fold: TurnFold) {
        self.real |= !matches!(entry, Entry::Notice(_) | Entry::Note(_));
        let at = self.entries.len();
        let is_tool = matches!(entry, Entry::Tool(_));
        let rev = Self::alloc_rev();
        self.entries.push(entry);
        self.revs.push(rev);
        self.folds.push(fold);
        if matches!(fold, TurnFold::Opener { .. }) {
            self.opener = Some(at);
        } else if is_tool && matches!(fold, TurnFold::Member) {
            self.count_tool_at_opener();
        }
    }

    /// Adds `entry` at `at`, with a fresh rev, outside any harness turn, shifting the turn lines below it.
    pub fn insert(&mut self, at: usize, entry: Entry) {
        self.insert_fold(at, entry, TurnFold::Plain);
    }

    /// Adds `entry` at `at`, with a fresh rev and its turn fold, shifting the turn lines below it.
    pub(super) fn insert_fold(&mut self, at: usize, entry: Entry, fold: TurnFold) {
        self.real |= !matches!(entry, Entry::Notice(_) | Entry::Note(_));
        let is_tool = matches!(entry, Entry::Tool(_));
        let rev = Self::alloc_rev();
        self.entries.insert(at, entry);
        self.revs.insert(at, rev);
        self.folds.insert(at, fold);
        self.turn_lines.shift(at, 1);
        if matches!(fold, TurnFold::Opener { .. }) {
            self.opener = Some(at);
        } else {
            if let Some(i) = self.opener {
                if i >= at {
                    self.opener = Some(i + 1);
                }
            }
            if is_tool && matches!(fold, TurnFold::Member) {
                self.count_tool_at_opener();
            }
        }
    }

    /// Adds one to the open Opener row's folded tool count and redraws it.
    fn count_tool_at_opener(&mut self) {
        if let Some(op) = self.opener {
            if let TurnFold::Opener { tools } = &mut self.folds[op] {
                *tools = tools.saturating_add(1);
                self.revs[op] = Self::alloc_rev();
            }
        }
    }

    /// Closes the open harness turn: later rows never raise its count.
    pub(super) fn close_turn(&mut self) {
        self.opener = None;
    }

    /// Removes the row at `at`, with its rev and fold, and the turn line keyed to it.
    pub fn remove(&mut self, at: usize) -> Entry {
        self.revs.remove(at);
        self.folds.remove(at);
        let entry = self.entries.remove(at);
        self.turn_lines.shift(at, -1);
        if self.opener == Some(at) {
            self.opener = None;
        } else if let Some(i) = self.opener {
            if i > at {
                self.opener = Some(i - 1);
            }
        }
        entry
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.revs.clear();
        self.folds.clear();
        self.real = false;
        self.turn_lines.clear();
        self.opener = None;
    }

    /// The turn fold of each row, parallel to the rows.
    pub fn turn_folds(&self) -> &[TurnFold] {
        &self.folds
    }

    /// Whether a row that is not a notice has been added since the last `clear`.
    pub fn has_real(&self) -> bool {
        self.real
    }

    /// Keeps the first `len` rows, with their revs and turn lines.
    pub fn truncate(&mut self, len: usize) {
        self.entries.truncate(len);
        self.revs.truncate(len);
        self.folds.truncate(len);
        self.turn_lines.truncate(len);
        if let Some(i) = self.opener {
            if i >= len {
                self.opener = None;
            }
        }
    }

    /// Puts `other`'s rows in front of this one's, with its turn lines: an older page reloaded
    /// carries its own turn footer lines and keeps the existing ones keyed to the same rows.
    pub(super) fn splice_front_rows(&mut self, other: Rows) {
        let Rows {
            entries,
            revs,
            real,
            turn_lines,
            folds,
            open_turn: _,
            open_round: _,
            opener: _,
        } = other;
        let added = entries.len();
        self.real |= real;
        self.opener = self.opener.map(|i| i + added);
        self.entries.splice(0..0, entries);
        self.revs.splice(0..0, revs);
        self.folds.splice(0..0, folds);
        self.turn_lines.shift(0, added as isize);
        self.turn_lines.merge(turn_lines);
    }

    /// Gives the row at `at` a fresh rev after an in-place change.
    pub fn touch(&mut self, at: usize) {
        self.revs[at] = Self::alloc_rev();
    }

    /// Stores the turn footer line closing the row at `row`, and gives the row a fresh rev so the
    /// transcript cache redraws it with its footer.
    pub(super) fn record_turn_line(&mut self, row: usize, line: TurnLine) {
        self.turn_lines.record(row, line);
        self.touch(row);
    }

    /// The turn footer lines, keyed by the row each closes. The transcript window passes the slice
    /// to the redesign's turn footer row.
    pub fn turn_lines(&self) -> &[(usize, TurnLine)] {
        self.turn_lines.as_slice()
    }

    pub fn into_vec(self) -> Vec<Entry> {
        self.entries
    }
}

impl Extend<Entry> for Rows {
    fn extend<I: IntoIterator<Item = Entry>>(&mut self, rows: I) {
        for row in rows {
            self.push(row);
        }
    }
}

impl Deref for Rows {
    type Target = [Entry];

    fn deref(&self) -> &[Entry] {
        &self.entries
    }
}

impl DerefMut for Rows {
    fn deref_mut(&mut self) -> &mut [Entry] {
        &mut self.entries
    }
}
