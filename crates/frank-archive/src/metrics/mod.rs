//! The metrics index: a sqlite database derived from the session journal. The journal stays the source of truth; the index can always be dropped and rebuilt from it.

pub mod cli_proxy;
mod copies;
pub mod cost_split;
pub mod failures;
pub mod forecast;
pub mod ingest;
pub mod plan_value;
mod price_book;
pub mod program;
pub(crate) mod program_diff;
pub mod query;
pub mod quota;
mod quota_history;
pub mod recent;
mod refusal;
pub mod rollup;
pub mod schema;
pub mod tokens;
mod tokens_cache;
pub mod trends;
mod usage_turn;

use std::collections::BTreeMap;

use rusqlite::Connection;

pub use price_book::price_stored_calls;
pub use program::{ImportReport, Sources};
pub use query::{
    CostSourceMix, Filter, Group, GroupBy, ReadSource, Report, Spend, TimingStat, Totals,
    cache_report_text, load_session_lanes, report, spend,
};
pub use rollup::{
    PruneReport, Reclaim, call_row_reads, ensure_generation, prune, rebuild_from_calls, reclaim,
    reset_call_row_reads, structure_revision,
};

/// The tokens the index counted for each served model, keyed by `COALESCE(model_served,
/// model_requested)`. A model with no counted call is absent from the map, never zero. Reads the
/// index as it stands, so a caller that wants a fresh count catches up first.
pub fn tokens_by_model(conn: &Connection) -> anyhow::Result<BTreeMap<String, u64>> {
    let report = query::report(
        conn,
        &query::Filter::default(),
        Some(query::GroupBy::Model),
        true,
    )?;
    Ok(report
        .groups
        .into_iter()
        .filter_map(|group| {
            let key = group.key?;
            let totals = &group.totals;
            Some((
                key,
                totals.input + totals.output + totals.cache_read + totals.cache_write,
            ))
        })
        .collect())
}
