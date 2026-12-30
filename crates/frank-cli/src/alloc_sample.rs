//! Sampled call sites for the allocation counter (cargo feature `alloc-sample`, dev-only).
//!
//! One backtrace is taken per `SAMPLE_BYTES` of counted allocation. A sample stands for the larger
//! of `SAMPLE_BYTES` and the allocation that crossed the boundary. `report` prints one line per
//! sample: `frank-alloc-sample <weight> <frank frames, innermost first>`.

use std::backtrace::Backtrace;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::alloc_count::quiet;

/// Allocated bytes between samples; a measurement knob.
const SAMPLE_BYTES: usize = 16384;
/// Most backtraces kept; a measurement knob.
const MAX_SAMPLES: usize = 65536;
/// Most `frank` frames printed per sample; a measurement knob.
const MAX_FRAMES: usize = 8;

/// Counted bytes since the last sample was taken.
static SAMPLE_ACC: AtomicUsize = AtomicUsize::new(0);
/// Backtraces with the bytes each stands for.
static SAMPLES: Mutex<Vec<(usize, Backtrace)>> = Mutex::new(Vec::new());

/// Called for every counted allocation of `size` bytes.
pub fn sample(size: usize) {
    let before = SAMPLE_ACC.fetch_add(size, Ordering::Relaxed);
    let after = before + size;
    if before / SAMPLE_BYTES == after / SAMPLE_BYTES {
        return;
    }
    // The capture allocates, so it runs quiet. Never block: this runs inside an allocation, and
    // a contended sample is skipped.
    quiet(|| {
        let bt = Backtrace::force_capture();
        if let Ok(mut samples) = SAMPLES.try_lock()
            && samples.len() < MAX_SAMPLES
        {
            samples.push((size.max(SAMPLE_BYTES), bt));
        }
    });
}

/// Writes one line per stored sample. The samples are taken out of the lock first, and the
/// symbols are resolved quiet, because resolving a backtrace holds std's own backtrace lock.
pub fn report(err: &mut impl Write) {
    let samples = SAMPLES
        .lock()
        .map(|mut s| std::mem::take(&mut *s))
        .unwrap_or_default();
    for (weight, bt) in &samples {
        let names = frank_frames(bt);
        let line = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(" ; ")
        };
        let _ = writeln!(err, "frank-alloc-sample {weight} {line}");
    }
}

/// The `frank` symbols of one sample, innermost first, without the hash suffix and without the
/// counter's own frames.
fn frank_frames(bt: &Backtrace) -> Vec<String> {
    bt.to_string()
        .lines()
        .filter_map(|line| {
            let (index, symbol) = line.trim_start().split_once(": ")?;
            if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(strip_hash(symbol))
        })
        .filter(|symbol| symbol.starts_with("frank") && !symbol.starts_with("frank::alloc_"))
        .take(MAX_FRAMES)
        .map(str::to_owned)
        .collect()
}

fn strip_hash(symbol: &str) -> &str {
    match symbol.rsplit_once("::h") {
        Some((name, hash)) if !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            name
        }
        _ => symbol,
    }
}
