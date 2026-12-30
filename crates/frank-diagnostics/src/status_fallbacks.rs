//! `frank status`'s build-fallback line: the local build fallbacks of the last 24 hours.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// The local build fallbacks of the last 24 hours, counted by their `why=` reason: the
/// `fallback=local` rows `tools/build-slot.sh` appends to `wait.log` under `BUILD_SLOT_DIR`
/// (default `/tmp/frank-build-slots`). A missing file is no rows.
pub(crate) fn build_fallbacks() {
    let dir = std::env::var_os("BUILD_SLOT_DIR")
        .map_or_else(|| PathBuf::from("/tmp/frank-build-slots"), PathBuf::from);
    let text = std::fs::read_to_string(dir.join("wait.log")).unwrap_or_default();
    let cutoff = chrono::Local::now().naive_local() - chrono::Duration::hours(24);
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for line in text.lines() {
        // Few rows are fallbacks, so the substring test spares the rest the field split.
        if !line.contains("fallback=local") {
            continue;
        }
        let mut fields = line.split_whitespace();
        let Some(stamp) = fields.next() else {
            continue;
        };
        // The fallback token test runs first because the timestamp parse dominates on large logs.
        if !fields.clone().any(|f| f == "fallback=local") {
            continue;
        }
        let recent = chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S")
            .is_ok_and(|t| t >= cutoff);
        if !recent {
            continue;
        }
        if let Some(why) = fields.find_map(|f| f.strip_prefix("why=")) {
            *counts.entry(why).or_default() += 1;
        }
    }
    if counts.is_empty() {
        println!("Local build fallbacks, last 24 h: none");
        return;
    }
    println!("Local build fallbacks, last 24 h:");
    for (why, count) in counts {
        println!("  {why:<28} {count}");
    }
}
