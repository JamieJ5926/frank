//! Heap counts for the runner: a global allocator that wraps `System` and counts live bytes, peak
//! live bytes and allocation calls. Lifted from `crates/frank-agent/examples/transcript_alloc.rs`,
//! with the allocation counter added.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counter;

unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            ALLOCS.fetch_add(1, Relaxed);
            let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(live, Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Relaxed);
    }

    /// A resize is one allocation call that changes the live size by the difference. The default
    /// would count the new block and then release the old one, so the peak would hold both.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            ALLOCS.fetch_add(1, Relaxed);
            let old_size = layout.size();
            if new_size >= old_size {
                let live = LIVE.fetch_add(new_size - old_size, Relaxed) + (new_size - old_size);
                PEAK.fetch_max(live, Relaxed);
            } else {
                LIVE.fetch_sub(old_size - new_size, Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: Counter = Counter;

/// The counters at one moment. `allocations` only grows; `live` and `peak` are bytes.
#[derive(Debug, Clone, Copy)]
pub struct Stats {
    pub allocations: usize,
    pub live: usize,
    pub peak: usize,
}

pub fn stats() -> Stats {
    Stats {
        allocations: ALLOCS.load(Relaxed),
        live: LIVE.load(Relaxed),
        peak: PEAK.load(Relaxed),
    }
}

/// Sets the peak to the live bytes now, so the next `stats().peak` is the peak since this call.
pub fn reset_peak() {
    PEAK.store(LIVE.load(Relaxed), Relaxed);
}
