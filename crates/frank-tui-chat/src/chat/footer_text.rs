//! Footer text: the elapsed, cost, duration and rate formatters, and the text builders for the
//! Redesign footer's rows.

use frank_fmt::text::fill;
use frank_fmt::token_format::{TokenFormat, format_tokens};

use super::look::FooterLook;

/// `elapsedSecondsFormat` under a minute, `elapsedMinutesFormat` under an hour, and
/// `elapsedHoursFormat` from an hour up, each filled with its count of that unit.
pub(crate) fn elapsed_text(secs: u64, look: &FooterLook) -> String {
    match secs {
        0..60 => fill(
            &look.elapsed_seconds_format,
            &[("value", &secs.to_string())],
        ),
        60..3600 => fill(
            &look.elapsed_minutes_format,
            &[("value", &(secs / 60).to_string())],
        ),
        _ => fill(
            &look.elapsed_hours_format,
            &[("value", &(secs / 3600).to_string())],
        ),
    }
}

/// Caps the places so `magnitude * 10^places` stays inside `u128` for every `i64` magnitude.
const MAX_COST_PLACES: usize = 18;

/// `costPrefix` then `nano` nano-USD as dollars, with the sign before the prefix for a credit, as
/// `Cost`'s `Display` prints `-$0.05`. The places follow the footer's cost rule: a magnitude below
/// `costSmallBelowCents` cents (one cent is 10_000_000 nano-USD) shows `costSmallDecimals` places,
/// else `costDecimals`. The magnitude is compared in integers, so a credit gets the same places as a
/// charge. The amount is computed in integers and rounded half away from zero at its last place, so
/// no float rounds it.
pub fn usd_text(nano: i64, look: &FooterLook) -> String {
    let magnitude = nano.unsigned_abs();
    let places = if u128::from(magnitude) < u128::from(look.cost_small_below_cents) * 10_000_000 {
        look.cost_small_decimals
    } else {
        look.cost_decimals
    };
    let places = places.min(MAX_COST_PLACES);
    let scale = 10u128.pow(places as u32);
    let units = (u128::from(magnitude) * scale + 500_000_000) / 1_000_000_000;
    let sign = if nano < 0 { "-" } else { "" };
    let whole = units / scale;
    let fraction = if places == 0 {
        String::new()
    } else {
        format!(".{:0width$}", units % scale, width = places)
    };
    format!("{sign}{}{whole}{fraction}", look.cost_prefix)
}

/// `millisFormat` under a second, `secondsFormat` from a second up, with `secondsDecimals` places.
/// The 1000 is the unit, not a setting.
pub(super) fn duration_text(ms: u64, look: &FooterLook) -> String {
    if ms < 1000 {
        fill(&look.millis_format, &[("value", &ms.to_string())])
    } else {
        let seconds = format!("{:.*}", look.seconds_decimals, ms as f64 / 1000.0);
        fill(&look.seconds_format, &[("value", &seconds)])
    }
}

/// A token rate with `rateDecimals` places.
pub(super) fn rate_text(rate: f64, look: &FooterLook) -> String {
    format!("{:.*}", look.rate_decimals, rate)
}

/// The footer's token bands at their defaults. The Redesign row builders take plain counts and no
/// look, so they print at those defaults: `assets/config/app.toml`'s `[chat.footer]` thresholds and
/// `assets/text/tui.toml`'s `kiloSuffix` and `megaSuffix`.
const TOKEN_FORMAT: TokenFormat<'static> = TokenFormat {
    plain_below: 1_000,
    kilo_decimal_below: 10_000,
    kilo_whole_below: 1_000_000,
    mega_decimal_below: 10_000_000,
    giga: None,
    decimal_places: 1,
    kilo_suffix: "k",
    mega_suffix: "M",
};

/// ` (cache 77%)`, or nothing when the prompt total was zero.
fn cache_suffix(cache_percent: Option<f64>) -> String {
    cache_percent.map_or_else(String::new, |pct| format!(" (cache {pct:.0}%)"))
}

/// The Redesign thinking row: `◇ thinking · 2.8s · 67 tok`. `secs` is the elapsed thinking
/// seconds and `tokens` its reasoning tokens.
pub(crate) fn thinking_text(secs: f64, tokens: u64) -> String {
    format!(
        "◇ thinking · {secs:.1}s · {} tok",
        format_tokens(tokens, &TOKEN_FORMAT)
    )
}

/// The Redesign turn row: `▣ 21:47 · model (effort) · 14s · 21.9k (cache 77%)`. A `None`
/// part draws nothing.
pub(crate) fn turn_text(
    time: &str,
    model: &str,
    effort: Option<&str>,
    secs: Option<u64>,
    tokens: Option<u64>,
    cache_percent: Option<f64>,
) -> String {
    let mut text = format!("▣ {time}");
    match effort {
        Some(effort) => text.push_str(&format!(" · {model} ({effort})")),
        None => text.push_str(&format!(" · {model}")),
    }
    if let Some(secs) = secs {
        text.push_str(&format!(" · {secs}s"));
    }
    if let Some(tokens) = tokens {
        text.push_str(&format!(
            " · {}{}",
            format_tokens(tokens, &TOKEN_FORMAT),
            cache_suffix(cache_percent)
        ));
    }
    text
}

/// The Redesign session total row: `Σ 21.9k (cache 77%)`.
pub(crate) fn session_total_text(total_text: &str, cache_percent: Option<f64>) -> String {
    format!("Σ {total_text}{}", cache_suffix(cache_percent))
}
