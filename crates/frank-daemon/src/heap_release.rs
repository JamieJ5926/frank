//! Returning freed heap pages to the OS once a lane settles or an idle session is evicted.
//!
//! glibc keeps the pages of a freed block in its arena until the process trims them, so the
//! memory a settled lane or an unloaded chat held stays resident. `malloc_trim(0)` walks every
//! arena and hands the free pages back. On macOS, libmalloc's malloc_zone_pressure_relief does the
//! same for every zone. Other platforms' allocators return pages without either call, so it is
//! compiled for glibc on Linux and for macOS only and does nothing elsewhere.
//!
//! The walk covers the whole heap, so it runs on its own thread and never on the daemon's event
//! loop. A trim holds the malloc locks the event loop allocates under, so trims keep at least
//! `daemon.releaseFreePagesGapSecs` between them. At most one trim runs; the requests that arrive
//! while it runs or during the gap after it cause exactly one more when the gap ends, so the pages
//! the last settle freed are still returned.
//!
//! The trim call is lifted from a reference harness's allocator module; the macOS call is libmalloc's own malloc_zone_pressure_relief.

/// Return the allocator's free pages to the OS, off the calling thread. Only frees memory the
/// process no longer uses. Needs no async runtime, so a drop during shutdown can call it.
///
/// The trim thread stays up for `gap` after each trim. No request is lost: each one either sees
/// `IDLE` and spawns the thread, or marks `REQUESTED`, which the thread reads before it goes
/// `IDLE` and answers with another trim.
pub fn release_free_pages(gap: std::time::Duration) {
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos")))]
    let _ = gap;
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos"))]
    {
        use std::sync::atomic::{AtomicU8, Ordering};

        const IDLE: u8 = 0;
        const RUNNING: u8 = 1;
        const REQUESTED: u8 = 2;
        static STATE: AtomicU8 = AtomicU8::new(IDLE);

        // A trim thread that is already up sees `REQUESTED` and runs once more.
        if STATE.swap(REQUESTED, Ordering::AcqRel) != IDLE {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("heap-trim".to_owned())
            .spawn(move || {
                loop {
                    // A swap, not a store: it reads the request it clears, so what the
                    // requester freed is visible to this trim.
                    STATE.swap(RUNNING, Ordering::AcqRel);
                    trim_free_pages();
                    std::thread::sleep(gap);
                    if STATE
                        .compare_exchange(RUNNING, IDLE, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        break;
                    }
                }
            });
        if let Err(error) = spawned {
            STATE.store(IDLE, Ordering::Release);
            eprintln!("frank-daemon: cannot start the heap trim thread: {error}");
        }
    }
}

/// Hand the allocator's free pages back to the OS. Thread-safe, and only touches free pages.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_free_pages() {
    // SAFETY: malloc_trim is thread-safe and only releases free pages.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(target_os = "macos")]
fn trim_free_pages() {
    // SAFETY: malloc_zone_pressure_relief is thread-safe, a null zone means every zone, and
    // it only releases pages the allocator holds free.
    unsafe {
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// libmalloc's malloc_trim: madvise-frees the free pages of `zone` (all zones when null).
    fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
}
