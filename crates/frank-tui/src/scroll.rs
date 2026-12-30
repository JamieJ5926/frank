//! Scroll position for the chat transcript.
//!
//! The view holds a window, not a buffer. v2 derives its rows from `Entry`
//! values on every frame, so a stored copy of the lines would be a second
//! source of truth. The view keeps only the first visible row, the painter's
//! [`Anchor`] for it and the size it last saw. The painter reports the current size through
//! [`ScrollView::visible`], and the scroll ops read that cached size.
//!
//! Interior mutability lets the painter resolve the top from a shared
//! reference.
//!
//! The page overlap is set by the caller: `[chat] scrollPageOverlapRows` in app.toml, passed to
//! [`ScrollView::new`].
//!
//! Lifted from earlier Frank release `crates/frank_tui/src/scroll.rs` at `362917b0`.
//! The follow-at-end rule comes from the upstream TypeScript terminal UI's `packages/tui/src/components/scroll-view.ts`
//! at `746d995`.

use std::cell::Cell;
use std::ops::Range;

/// Where a detached view's top row sits in the content, in terms of the item it is in, so the
/// painter can find it again after rows above it change height or the content wraps anew. The
/// painter makes and reads it; the view only keeps it beside the offset it was taken at.
#[derive(Clone, Copy, Debug)]
pub struct Anchor {
    /// The item's index, and the state id it had.
    pub item: usize,
    pub rev: u64,
    /// Rows between the top row and the item's first row, when the top row is in the gap above it.
    pub gap: usize,
    /// The top row, counted from the item's first row, at `width`.
    pub row: usize,
    pub width: u16,
    /// The same place in the item's text, for another width: rows of chrome above the next text
    /// row, that row's logical line and the characters of the line before it.
    pub text: Option<(usize, usize, usize)>,
}

#[derive(Clone, Debug)]
pub struct ScrollView {
    offset: Cell<usize>,
    follow: Cell<bool>,
    last_view_h: Cell<usize>,
    last_total: Cell<usize>,
    page_overlap: usize,
    /// Set when rows were inserted above the view. The next `visible` moves the offset down by the
    /// rows that grew, so the rows on screen stay where they were.
    grew_above: Cell<bool>,
    /// The painter's anchor and the offset it describes. A scroll op moves the offset off it.
    anchor: Cell<Option<(usize, Anchor)>>,
}

impl ScrollView {
    /// Starts pinned to the bottom with no rows seen. `page_overlap` is the rows a page keeps from the
    /// previous one; the app passes `[chat] scrollPageOverlapRows`, whose default of 4 is the upstream TypeScript UI's
    /// PAGE_SCROLL_OVERLAP (packages/tui/src/tui-alt-screen.ts:76).
    pub fn new(page_overlap: usize) -> Self {
        Self {
            offset: Cell::new(0),
            follow: Cell::new(true),
            last_view_h: Cell::new(1),
            last_total: Cell::new(0),
            page_overlap,
            grew_above: Cell::new(false),
            anchor: Cell::new(None),
        }
    }

    /// The anchor of the current top row: none while following, after a scroll op moved the view,
    /// or while rows inserted above wait to be applied.
    pub fn anchor(&self) -> Option<Anchor> {
        let (offset, anchor) = self.anchor.get()?;
        (offset == self.offset.get() && !self.follow.get() && !self.grew_above.get())
            .then_some(anchor)
    }

    /// Keeps `anchor` as the description of the current top row.
    pub fn hold(&self, anchor: Option<Anchor>) {
        self.anchor
            .set(anchor.map(|anchor| (self.offset.get(), anchor)));
    }

    /// Moves the top to where the painter found the anchored row, before `visible` clamps it.
    pub fn reanchor(&self, top: usize) {
        self.offset.set(top);
    }

    /// Puts back the state `saved` holds. A frame that lays its rows out more than once starts
    /// each pass from the same state, so a pass at the wrong size leaves nothing behind.
    pub fn restore(&self, saved: &ScrollView) {
        self.offset.set(saved.offset.get());
        self.follow.set(saved.follow.get());
        self.last_view_h.set(saved.last_view_h.get());
        self.last_total.set(saved.last_total.get());
        self.grew_above.set(saved.grew_above.get());
        self.anchor.set(saved.anchor.get());
    }

    /// Records `total` and `view_h`, then returns the rows to draw. A pinned view shows the last full page. A detached view clamps its offset into the last full page. Empty input yields `0..0`. A zero-row pane draws nothing and leaves the offset and follow state alone.
    pub fn visible(&self, total: usize, view_h: usize) -> Range<usize> {
        let grew = if self.grew_above.take() {
            total.saturating_sub(self.last_total.get())
        } else {
            0
        };
        self.last_total.set(total);
        self.last_view_h.set(view_h);
        if total == 0 {
            self.offset.set(0);
            return 0..0;
        }
        if view_h == 0 {
            return 0..0;
        }
        let max_top = total.saturating_sub(view_h);
        let top = if self.follow.get() {
            max_top
        } else {
            (self.offset.get() + grew).min(max_top)
        };
        self.offset.set(top);
        if top == max_top {
            // As the upstream TypeScript UI does (scroll-view.ts:197-199), a clamp onto the last page pins the view, so later growth still shows.
            self.follow.set(true);
        }
        top..(top + view_h).min(total)
    }

    /// Moves up one page step and clamps at the first row. Any move above the last full page breaks follow. A zero-row pane has no page to move through, so this does nothing.
    pub fn page_up(&mut self) {
        if self.last_view_h.get() == 0 {
            return;
        }
        let max_top = self.max_top();
        let top = self
            .offset
            .get()
            .min(max_top)
            .saturating_sub(self.page_step());
        self.offset.set(top);
        self.follow.set(top >= max_top);
    }

    /// Moves down one page step and clamps at the last full page. Reaching that page re-pins follow. A zero-row pane has no page to move through, so this does nothing.
    pub fn page_down(&mut self) {
        if self.last_view_h.get() == 0 {
            return;
        }
        let max_top = self.max_top();
        let top = (self.offset.get().min(max_top) + self.page_step()).min(max_top);
        self.offset.set(top);
        self.follow.set(top >= max_top);
    }

    /// Moves up `rows` rows, clamped at the first row. Any move above the last full page breaks follow.
    pub fn line_up(&mut self, rows: usize) {
        let max_top = self.max_top();
        let top = self.offset.get().min(max_top).saturating_sub(rows);
        self.offset.set(top);
        self.follow.set(top >= max_top);
    }

    /// Moves down `rows` rows, clamped at the last full page. Reaching that page re-pins follow.
    pub fn line_down(&mut self, rows: usize) {
        let max_top = self.max_top();
        let top = self
            .offset
            .get()
            .min(max_top)
            .saturating_add(rows)
            .min(max_top);
        self.offset.set(top);
        self.follow.set(top >= max_top);
    }

    /// Jumps to the first row. Follow holds only when the whole transcript fits the view.
    pub fn go_top(&mut self) {
        let max_top = self.max_top();
        self.offset.set(0);
        self.follow.set(max_top == 0);
    }

    /// Jumps to the last full page and pins follow.
    pub fn go_bottom(&mut self) {
        self.offset.set(self.max_top());
        self.follow.set(true);
    }

    /// Puts the view at `offset` and detaches it from the bottom, the restore side of a saved
    /// position. The next `visible` clamps an offset past the last full page into it.
    pub fn set_offset(&mut self, offset: usize) {
        self.offset.set(offset);
        self.follow.set(false);
    }

    /// Records that rows were inserted above the view, so the next paint keeps the rows on screen
    /// where they were: the offset moves down by the rows the transcript grew by.
    pub fn rows_inserted_above(&mut self) {
        self.grew_above.set(true);
    }

    /// Reports whether the view tracks the bottom of the transcript.
    pub fn is_following(&self) -> bool {
        self.follow.get()
    }

    /// Reports whether the view shows the first row of the transcript. Rows inserted above that no
    /// paint has applied yet already put the view off the top, so a queued page-up cannot re-fetch.
    pub fn at_top(&self) -> bool {
        self.offset.get() == 0 && !self.grew_above.get()
    }

    /// Returns the top row that the last scroll op or paint resolved.
    pub fn offset(&self) -> usize {
        self.offset.get()
    }

    /// The total rows and view height the last paint recorded.
    pub fn painted_rows(&self) -> (usize, usize) {
        (self.last_total.get(), self.last_view_h.get())
    }

    /// Whether the last paint had more rows than its pane, so a scrollbar shows.
    pub fn overflows(&self) -> bool {
        self.last_total.get() > self.last_view_h.get()
    }

    /// The scrollbar thumb's rows for the last paint: a track of `view_h` rows, the thumb `view_h`
    /// squared over the total long (at least one row), placed in proportion to the offset. `None`
    /// when the pane is empty or every row fits. the upstream Rust terminal UI's `ui.rs` thumb sizing.
    pub fn thumb_span(&self) -> Option<Range<usize>> {
        let (total, view_h) = (self.last_total.get(), self.last_view_h.get());
        if view_h == 0 || total <= view_h {
            return None;
        }
        let max = self.max_top();
        let len = (view_h * view_h).div_ceil(total).clamp(1, view_h);
        let start = self.offset.get().min(max) * (view_h - len) / max;
        Some(start..start + len)
    }

    /// The largest top row for the last paint: total rows less the view height, zero when all fit.
    pub fn max_top(&self) -> usize {
        self.last_total.get().saturating_sub(self.view_h())
    }

    /// The view height. A zero-row frame reads as one row, so the arithmetic never sees 0.
    fn view_h(&self) -> usize {
        self.last_view_h.get().max(1)
    }

    /// One page step: the view height less the overlap, and at least one row.
    fn page_step(&self) -> usize {
        self.view_h().saturating_sub(self.page_overlap).max(1)
    }
}
