//! The Usage tab's HUD summary: the window's request count, and the overall cache hit rate when the token totals are known.

use frank_panel_wire::PanelState;

/// The cache hit rate percent of a set of token totals: cache reads over input, cache reads and
/// cache writes. `None` when the prompt total is zero, so no rate prints over no tokens.
pub fn cache_percent(input: u64, cache_read: u64, cache_write: u64) -> Option<f64> {
    let prompt = input + cache_read + cache_write;
    (prompt > 0).then(|| 100.0 * cache_read as f64 / prompt as f64)
}

pub(super) fn summary(document: &PanelState) -> Option<String> {
    let usage = document.usage.as_ref()?;
    let requests = usage.totals.requests;
    // The overall cache hit rate, as the sidebar's Usage tab computes it (`hit_rate`).
    let cache = document.token_usage.as_ref().and_then(|tokens| {
        let totals = &tokens.totals;
        cache_percent(totals.input, totals.cache_read, totals.cache_write)
    });
    Some(match cache {
        Some(rate) => format!("{requests} requests · cache {rate:.1}%"),
        None => format!("{requests} requests"),
    })
}

