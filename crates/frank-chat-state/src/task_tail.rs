//! The live tails of a running `task` card: one `TranscriptTail` per running child, keyed by the
//! call that spawned it and the child's row index. A slot survives while its index and session
//! file stay the same, so its offset and lines carry from one poll to the next.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use frank_tools_lanes::tools::task::tail::TranscriptTail;
use frank_theme::chat_theme;

#[derive(Default)]
pub(super) struct TaskTails {
    slots: BTreeMap<(String, usize), TranscriptTail>,
}

/// The slot keys only: a tail holds a file's offset and lines, which a debug line does not need.
impl fmt::Debug for TaskTails {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.slots.keys()).finish()
    }
}

impl TaskTails {
    /// Makes call `call`'s slots match `running`: keeps a slot whose index and path are unchanged,
    /// adds new ones, and drops the rest of that call's slots.
    pub(super) fn note(&mut self, call: &str, running: Vec<(usize, PathBuf)>) {
        self.slots.retain(|(id, index), tail| {
            id != call
                || running
                    .iter()
                    .any(|(i, path)| i == index && path.as_path() == tail.path())
        });
        for (index, path) in running {
            self.slots
                .entry((call.to_owned(), index))
                .or_insert_with(|| TranscriptTail::new(path));
        }
    }

    pub(super) fn forget(&mut self, call: &str) {
        self.slots.retain(|(id, _), _| id.as_str() != call);
    }

    pub(super) fn is_live(&self) -> bool {
        !self.slots.is_empty()
    }

    /// The distinct call ids with a slot, in order.
    pub(super) fn calls(&self) -> Vec<String> {
        let mut calls: Vec<String> = self.slots.keys().map(|(id, _)| id.clone()).collect();
        calls.dedup();
        calls
    }

    /// Polls every tail and returns the distinct call ids whose tail changed.
    pub(super) fn poll(
        &mut self,
        max_bytes: u64,
        keep: usize,
        look: &chat_theme::Look,
    ) -> Vec<String> {
        let mut changed: Vec<String> = Vec::new();
        for ((id, _), tail) in &mut self.slots {
            if tail.poll(max_bytes, keep, look) && changed.last() != Some(id) {
                changed.push(id.clone());
            }
        }
        changed
    }

    /// The tail path of each child of call `call`, keyed by its row index.
    pub(super) fn paths(&self, call: &str) -> Vec<(usize, PathBuf)> {
        self.slots
            .iter()
            .filter(|((id, _), _)| id.as_str() == call)
            .map(|((_, index), tail)| (*index, tail.path().to_path_buf()))
            .collect()
    }

    /// The lines of child `index` of call `call`; empty when no slot holds it.
    pub(super) fn lines(&self, call: &str, index: usize) -> Vec<String> {
        self.slots
            .get(&(call.to_owned(), index))
            .map_or_else(Vec::new, TranscriptTail::lines)
    }
}
