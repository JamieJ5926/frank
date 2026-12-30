//! The Hooks tab's cursor: the index of the hook the tab describes, in draw order. It lives in the
//! chat's Sidebar (`TabViews`), so `[` and `]` leave it where it was.

use std::cell::Cell;

#[derive(Debug, Clone, Default)]
pub struct Cursor(Cell<usize>);

impl Cursor {
    /// The cursor, clamped to the last of `count` hooks. A list that shrank pulls the cursor back in.
    pub fn get(&self, count: usize) -> usize {
        let at = self.0.get().min(count.saturating_sub(1));
        self.0.set(at);
        at
    }

    /// Moves the cursor by `delta` and wraps it within `count` hooks. With no hooks the cursor stays
    /// where it was and reads 0.
    pub fn step(&self, delta: isize, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        let next = (self.get(count).cast_signed() + delta)
            .rem_euclid(count.cast_signed())
            .cast_unsigned();
        self.0.set(next);
        next
    }
}
