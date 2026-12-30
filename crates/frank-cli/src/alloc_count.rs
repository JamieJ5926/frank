//! Allocation counters for measurement (cargo feature `alloc-count`, dev-only).
//!
//! With the feature, the global allocator is [`Counter`]: the system allocator plus relaxed
//! process-wide counters. `main` calls [`report`] as the process ends, which writes one line:
//!
//! ```text
//! frank-alloc bytes=<total> calls=<calls> peak_live=<peak>
//! ```
//!
//! `bytes` is every size requested by `alloc` and `alloc_zeroed` plus the new size of every
//! `realloc`; `calls` counts those three entry points; `peak_live` is the most bytes held at once.
//! Allocations made by the measurement itself are not counted. The `alloc-sample` feature adds
//! sampled call sites (`alloc_sample`); it costs CPU and memory, so the metric build is
//! `alloc-count` alone.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Bytes requested by `alloc`, `alloc_zeroed` and `realloc`.
static BYTES: AtomicUsize = AtomicUsize::new(0);
/// Calls to `alloc`, `alloc_zeroed` and `realloc`.
static CALLS: AtomicUsize = AtomicUsize::new(0);
/// Bytes currently held.
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Maximum of [`LIVE`].
static PEAK: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Set while the measurement itself allocates, so its own allocations are not counted.
    static QUIET: Cell<bool> = const { Cell::new(false) };
}

/// Runs `body` with counting off on this thread.
pub(crate) fn quiet<T>(body: impl FnOnce() -> T) -> T {
    QUIET.with(|quiet| quiet.set(true));
    let out = body();
    QUIET.with(|quiet| quiet.set(false));
    out
}

/// True when this allocation belongs to the program. A thread whose thread-local is gone counts as quiet.
fn counted() -> bool {
    QUIET.try_with(|quiet| !quiet.get()).unwrap_or(false)
}

/// System allocator with allocation counters.
pub struct Counter;

// SAFETY: every method forwards to `System` with its arguments unchanged and returns its result;
// the counter updates beside it never allocate.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc`'s contract, which is forwarded unchanged to System.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && counted() {
            grew(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc_zeroed`'s contract, which is forwarded unchanged to System.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() && counted() {
            grew(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if counted() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        // SAFETY: `ptr` came from this allocator with `layout`, so the caller's `dealloc` contract holds for System.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: `ptr` came from this allocator with `layout`, so the caller's `realloc` contract holds for System.
        let grown = unsafe { System.realloc(ptr, layout, new_size) };
        if !grown.is_null() && counted() {
            BYTES.fetch_add(new_size, Ordering::Relaxed);
            CALLS.fetch_add(1, Ordering::Relaxed);
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            let live = LIVE.fetch_add(new_size, Ordering::Relaxed) + new_size;
            PEAK.fetch_max(live, Ordering::Relaxed);
            #[cfg(feature = "alloc-sample")]
            crate::alloc_sample::sample(new_size);
        }
        grown
    }
}

fn grew(size: usize) {
    BYTES.fetch_add(size, Ordering::Relaxed);
    CALLS.fetch_add(1, Ordering::Relaxed);
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
    #[cfg(feature = "alloc-sample")]
    crate::alloc_sample::sample(size);
}

/// Writes the totals to stderr as one `frank-alloc` line, then the samples when `alloc-sample` is on.
/// A closed stderr is not an error to report from the end of the process, so write results are dropped.
pub fn report() {
    quiet(|| {
        let mut err = std::io::stderr();
        let _ = writeln!(
            err,
            "frank-alloc bytes={} calls={} peak_live={}",
            BYTES.load(Ordering::Relaxed),
            CALLS.load(Ordering::Relaxed),
            PEAK.load(Ordering::Relaxed),
        );
        #[cfg(feature = "alloc-sample")]
        crate::alloc_sample::report(&mut err);
    });
}
