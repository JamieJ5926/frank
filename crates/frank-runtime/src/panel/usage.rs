use std::collections::BTreeMap;

use frank_panel_wire::{UsageInfo, UsageRequest, UsageTally};

use frank_archive::usage::UsageSnapshot;

/// The `usage` section: absent when the window holds no request, never an empty document. `requests`
/// keeps the newest `rows` records (every one when `rows` is 0); the groupings and totals still
/// cover the whole window.
pub(super) fn usage_section(snapshot: &UsageSnapshot, rows: usize) -> Option<UsageInfo> {
    let shown = match rows {
        0 => snapshot.records.as_slice(),
        rows => &snapshot.records[snapshot.records.len().saturating_sub(rows)..],
    };
    let requests: Vec<UsageRequest> = shown
        .iter()
        .map(|record| UsageRequest {
            at_ms: record.at_ms,
            provider: record.provider.clone(),
            model: record.model.clone(),
            account: record.account.clone(),
            input: record.input,
            output: record.output,
            total_tokens: record.total_tokens,
            cost_nano_usd: record.cost_nano_usd,
            ok: record.ok,
            reason: record.reason.clone(),
        })
        .collect();
    if requests.is_empty() {
        return None;
    }
    Some(UsageInfo {
        window_days: snapshot.window_days,
        requests,
        by_provider: snapshot.by_provider.iter().map(usage_tally).collect(),
        by_model: snapshot.by_model.iter().map(usage_tally).collect(),
        by_account: snapshot.by_account.iter().map(usage_tally).collect(),
        totals: usage_tally(&snapshot.totals),
        // This builder has no agent dir; the chat panel fills the names where it has one.
        account_names: BTreeMap::new(),
    })
}

fn usage_tally(tally: &frank_archive::usage::Tally) -> UsageTally {
    UsageTally {
        key: tally.key.clone(),
        requests: tally.requests,
        total_tokens: tally.total_tokens,
        cost_nano_usd: tally.cost_nano_usd,
    }
}
