//! The daemon binary's heap profiling behind the `dhat-heap` feature. `FRANK_DHAT_OUT` names the
//! profile file, and the process id is appended to it; without it dhat writes `dhat-heap.json`.
//! Compiled only with the feature, so a default build links no dhat.

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

/// Starts the heap profiler when the feature is on. The profile is written when the returned guard
/// drops, so the caller binds it for the whole of `main`. A process that leaves through
/// `std::process::exit` drops nothing, so it writes no profile.
#[cfg(feature = "dhat-heap")]
pub fn start() -> dhat::Profiler {
    // Full stacks: tools/mem-attribute.py buckets each allocation by its frank frame, which can sit
    // deeper than dhat's default cut of 10 frames.
    let builder = dhat::Profiler::builder().trim_backtraces(None);
    let builder = match std::env::var_os("FRANK_DHAT_OUT") {
        // The daemon's lanes are children that inherit the variable, so each process appends its pid
        // and no two processes write one file.
        Some(path) => {
            let mut named = path;
            named.push(format!(".{}", std::process::id()));
            builder.file_name(named)
        }
        None => builder,
    };
    builder.build()
}
