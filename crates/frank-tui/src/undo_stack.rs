//! Clone-on-push undo stack, ported from the TypeScript terminal UI
//! `packages/tui/src/undo-stack.ts` at `746d995`.
//!
//! The donor stores `structuredClone` snapshots; here the state type carries the
//! `Clone` bound. Snapshots are stored by value: the stack keeps the newest
//! 100 and drops the oldest. Popped snapshots move out directly.

/// Most snapshots kept; the oldest is dropped past this (donor `MAX_UNDO_STACK`).
const MAX_SNAPSHOTS: usize = 100;

/// Stack of state snapshots, newest last.
#[derive(Debug, Clone)]
pub struct UndoStack<S> {
    stack: Vec<S>,
}

// No Default impl: deriving it would force a spurious S: Default bound, and
// hand-writing it duplicates new(). Callers use UndoStack::new().
#[allow(clippy::new_without_default)]
impl<S: Clone> UndoStack<S> {
    pub fn new() -> Self {
        Self { stack: Vec::new() }
    }
    /// Push `state` onto the stack, dropping the oldest snapshot when the stack is full.
    pub fn push(&mut self, state: S) {
        if self.stack.len() == MAX_SNAPSHOTS {
            self.stack.remove(0);
        }
        self.stack.push(state);
    }

    /// Pop and return the newest snapshot, or `None` when empty.
    pub fn pop(&mut self) -> Option<S> {
        self.stack.pop()
    }

    /// Drop all snapshots.
    pub fn clear(&mut self) {
        self.stack.clear();
    }
}
