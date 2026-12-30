//! The Usage tab's sample for the gallery: a token view with cache reads and writes, so the cache rows draw.

use frank_sidebar as sidebar;

use super::PanelView;

/// Feeds the sample token view to the sidebar, shows the Usage tab when the gallery runs with `usage`, and returns the panel.
pub fn with_usage(panel: PanelView) -> PanelView {
    sidebar::set_token_usage(Some(token_view()));
    if std::env::args().any(|arg| arg == "usage") {
        sidebar::show("Usage");
    }
    panel
}

fn token_view() -> sidebar::TokenView {
    let row = |key: &str, input: u64, output: u64, cache_read: u64, cache_write: u64| sidebar::TokenRow {
        key: key.to_owned(),
        calls: 12,
        input,
        output,
        cache_read,
        cache_write,
        reasoning: 0,
        cost_nano_usd: None,
        failed: None,
        paid_cost_nano_usd: None,
        list_cost_nano_usd: None,
        account_tokens: None,
        account_use: None,
    };
    let bucket = |label: &str, cache_read: u64| sidebar::TokenBucketView {
        at_ms: 0,
        total: 27_300 + cache_read,
        input: 23_000,
        output: 3_300,
        cache_read,
        cache_write: 1_000,
        cost_nano_usd: None,
        label: label.to_owned(),
    };
    let models = vec![
        row("anthropic/claude-sonnet-5", 42_000, 6_000, 120_000, 3_000),
        row("vercel/zai/glm-5.3-flash", 18_000, 2_500, 60_000, 0),
        row("openai/gpt-6", 9_000, 1_500, 0, 0),
    ];
    let mut totals = row("all", 0, 0, 0, 0);
    for model in &models {
        totals.input += model.input;
        totals.output += model.output;
        totals.cache_read += model.cache_read;
        totals.cache_write += model.cache_write;
    }
    sidebar::TokenView {
        ranges: vec![sidebar::TokenRangeView {
            label: "day".to_owned(),
            span_ms: 86_400_000,
            bucket_ms: 3_600_000,
            totals,
            series: vec![bucket("12:00", 40_000), bucket("13:00", 60_000), bucket("14:00", 80_000)],
            by_model: models,
            rest_models: Vec::new(),
            by_seat: Vec::new(),
            rest_seats: Vec::new(),
            by_lane: Vec::new(),
        }],
    }
}
