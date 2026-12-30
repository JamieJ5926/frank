//! The Usage tab's Tokens block: the window's token totals, the cache hit rate, the per-hour and
//! per-day token bars, and the by-model and by-lane tallies. Drawn only when
//! `document.token_usage` is set.

use frank_fmt::token_format::TokenFormat;
use frank_tui_chat::chat::PanelLook;
use frank_tui_chat::chat::look::FooterLook;
use frank_panel_wire::{TokenBucket, TokenTally, TokenUsage, day_label, hour_label};
use ratatui::text::Line;

use crate::devices::meter_row::{bar_spans, ramp};
use crate::{PanelRow, cost, count, heading, panel_rows};

pub fn token_rows(
    look: &PanelLook,
    tokens: &TokenFormat<'_>,
    footer: &FooterLook,
    usage: &TokenUsage,
) -> Vec<Line<'static>> {
    let totals = &usage.totals;
    let mut rows = vec![heading(
        look,
        &format!("{} {}d", look.theme.panel_label_window, usage.window_days),
    )];
    let hit = cache_hit_rate(totals.input, totals.cache_read, totals.cache_write);
    let summary = vec![
        PanelRow::new(
            &look.theme.panel_label_tokens,
            format!(
                "{} · in {} · out {} · cache read {} · cache write {} · reasoning {}",
                count(Some(tally_total(totals)), tokens),
                count(Some(totals.input), tokens),
                count(Some(totals.output), tokens),
                count(Some(totals.cache_read), tokens),
                count(Some(totals.cache_write), tokens),
                count(Some(totals.reasoning), tokens),
            ),
        ),
        PanelRow::new(
            &look.theme.panel_label_cache,
            format!("{:.1}%", hit * 100.0),
        ),
    ];
    rows.extend(panel_rows(look, summary));
    rows.extend(bucket_rows(
        look,
        tokens,
        &look.theme.panel_label_per_hour,
        &usage.hour_rows(),
        hour_label,
    ));
    rows.extend(bucket_rows(
        look,
        tokens,
        &look.theme.panel_label_per_day,
        &usage.day_rows(),
        day_label,
    ));
    rows.push(Line::default());
    rows.push(heading(look, &look.theme.panel_label_model));
    rows.extend(tally_rows(look, tokens, footer, &usage.by_model, |key| key));
    rows.push(Line::default());
    rows.push(heading(look, &look.theme.panel_label_lane));
    rows.extend(tally_rows(look, tokens, footer, &usage.by_lane, lane_label));
    rows
}

/// Cache reads over every prompt token: `cache_read / (input + cache_read + cache_write)`, and 0
/// when that sum is 0.
fn cache_hit_rate(input: u64, cache_read: u64, cache_write: u64) -> f64 {
    let prompt = input + cache_read + cache_write;
    if prompt == 0 {
        0.0
    } else {
        cache_read as f64 / prompt as f64
    }
}

/// Every token a tally counts: input, output, cache read and cache write. Reasoning is not added: it is
/// already part of output.
fn tally_total(tally: &TokenTally) -> u64 {
    tally.input + tally.output + tally.cache_read + tally.cache_write
}

/// A blank line, a heading and one row per bucket, each with a bar scaled to the largest bucket.
/// Nothing when there are no buckets.
fn bucket_rows(
    look: &PanelLook,
    tokens: &TokenFormat<'_>,
    title: &str,
    buckets: &[TokenBucket],
    label: fn(u64) -> String,
) -> Vec<Line<'static>> {
    if buckets.is_empty() {
        return Vec::new();
    }
    let max_total = buckets
        .iter()
        .map(|bucket| bucket.total())
        .max()
        .unwrap_or(0);
    let table = buckets
        .iter()
        .map(|bucket| {
            let total = bucket.total();
            let fraction = if max_total == 0 {
                0.0
            } else {
                total as f64 / max_total as f64
            };
            PanelRow::new(label(bucket.at_ms), count(Some(total), tokens)).bar(bar_spans(
                look,
                fraction,
                ramp(look, fraction),
            ))
        })
        .collect();
    let mut lines = vec![Line::default(), heading(look, title)];
    lines.extend(panel_rows(look, table));
    lines
}

/// The lane tally's display key: the text after the last `#` of `<parent>#<child>`, or the whole
/// key when it has no `#` (`root` and `other`).
fn lane_label(key: &str) -> &str {
    key.rsplit_once('#').map_or(key, |(_, child)| child)
}

/// One row per tally: the display key, then its calls, its total tokens and its cost.
fn tally_rows(
    look: &PanelLook,
    tokens: &TokenFormat<'_>,
    footer: &FooterLook,
    tallies: &[TokenTally],
    display: impl Fn(&str) -> &str,
) -> Vec<Line<'static>> {
    let table = tallies
        .iter()
        .map(|tally| {
            PanelRow::new(
                display(&tally.key),
                format!(
                    "{} calls · {} tok · {}",
                    tally.calls,
                    count(Some(tally_total(tally)), tokens),
                    cost(tally.cost_nano_usd, footer)
                ),
            )
        })
        .collect();
    panel_rows(look, table)
}
