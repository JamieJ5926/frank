use frank_panel_wire::{CostInfo, SpeedInfo, TokenCounts};
use frank_types::{Usage, tokens_per_second};

use super::{LiveDecode, Measures};

fn live_decode_tps(live: &LiveDecode, chars_per_token: u64) -> Option<f64> {
    if chars_per_token == 0 {
        return None;
    }
    Some(tokens_per_second(Some(live.chars), Some(live.elapsed_ms))? / chars_per_token as f64)
}

pub(super) fn token_counts(usage: &Usage, measured: &Measures) -> TokenCounts {
    TokenCounts {
        input: usage.input,
        output: usage.output,
        cache_read: usage.cache_read,
        cache_write: usage.cache_write,
        total: measured.total_tokens,
        cost: measured.cost_nano_usd.map(|nano_usd| CostInfo {
            nano_usd,
            source: "catalog".to_owned(),
        }),
    }
}

/// While a turn streams, `decodeTps` is the live estimate; the other figures stay the last
/// reply's.
pub(super) fn speed(
    live: Option<&LiveDecode>,
    chars_per_token: u64,
    measured: Option<&Measures>,
) -> Option<SpeedInfo> {
    let prefill_tps = measured.and_then(|m| m.prefill_tps);
    let ttft_ms = measured.and_then(|m| m.ttft_ms);
    match (live, measured) {
        (Some(live), _) => Some(SpeedInfo {
            decode_tps: live_decode_tps(live, chars_per_token),
            prefill_tps,
            ttft_ms,
            window_ms: Some(live.elapsed_ms).filter(|ms| *ms > 0),
        }),
        (None, Some(m)) => Some(SpeedInfo {
            decode_tps: m.decode_tps,
            prefill_tps,
            ttft_ms,
            window_ms: m.decode_window_ms,
        }),
        (None, None) => None,
    }
}
