//! The compiled regex cache for the bash interceptor patterns.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// Compiled interceptor patterns, keyed by pattern text. Each pattern compiles once per process,
/// not once per settings validation or per `BashTool::new`. A pattern that fails to compile is
/// not cached, so its error reports on every validation. The `agent_loop.rs` `VALIDATORS`
/// `LazyLock<Mutex<HashMap<...>>>` idiom, keyed by the pattern string itself: distinct patterns
/// cannot collide, and a valid pattern matches exactly as the compile it replaces did.
static COMPILED: LazyLock<Mutex<HashMap<String, Arc<regex::Regex>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The regex of `pattern`, compiled once per process and shared by every caller that holds the
/// same text: `BashTool::new` in `invoke` and the runtime's settings validation. `Err` is the
/// `regex::Error` of the one compile site in this cache, so an invalid pattern is rejected with
/// the same message on every call.
pub fn compiled_interceptor(pattern: &str) -> Result<Arc<regex::Regex>, regex::Error> {
    // The map lock is held across the compile: patterns are few and settings-time, and holding it
    // keeps one compile per pattern even under concurrent first use, with no second check after.
    let mut cache = COMPILED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(re) = cache.get(pattern) {
        return Ok(Arc::clone(re));
    }
    let re = Arc::new(regex::Regex::new(pattern)?);
    cache.insert(pattern.to_owned(), Arc::clone(&re));
    Ok(re)
}
