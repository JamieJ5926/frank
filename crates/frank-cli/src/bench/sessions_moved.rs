use std::fs;
use std::path::Path;

use anyhow::ensure;
use frank_archive::index;
use frank_archive::metrics::{self, Filter, GroupBy};
use frank_runtime::runtime::setup::Setup;

use super::super::{Ctx, Part, Row, Unit};
use super::{TUI_COLS, TUI_ROWS, TuiSample, median};

pub(super) fn tui_rows(found: &[TuiSample]) -> Vec<Row> {
    let (Some(first), Some(last)) = (found.first(), found.last()) else {
        return Vec::new();
    };
    let grown = last.count as f64 / first.count as f64;
    let ratio = |pick: fn(&TuiSample) -> &Vec<f64>| median(pick(last)) / median(pick(first));
    let scaling = |what: &str, ratio: f64| -> String {
        if ratio < 2.0 {
            format!("{what}; flat ({ratio:.1}x) while entries grow {grown:.0}x")
        } else {
            format!("{what}; grows {ratio:.1}x for {grown:.0}x the entries")
        }
    };
    let mut rows = Vec::new();
    for sample in found {
        let count = sample.count;
        rows.push(Row::from_samples(
            Part::Tui,
            format!("frame build cold {count} entries"),
            Unit::Ms,
            sample.cold.clone(),
            scaling(
                "markdown wrap and styling of every entry after a width change, CPU in frank-tui",
                ratio(|s| &s.cold),
            ),
        ));
        rows.push(Row::from_samples(
            Part::Tui,
            format!("frame draw warm {count} entries"),
            Unit::Ms,
            sample.warm.clone(),
            scaling(
                &format!("paint of the {TUI_COLS}x{TUI_ROWS} window with the row cache warm, in-process TestBackend"),
                ratio(|s| &s.warm),
            ),
        ));
        rows.push(Row::from_samples(
            Part::Tui,
            format!("frame draw one new entry {count} entries"),
            Unit::Ms,
            sample.incremental.clone(),
            scaling(
                "wrapping the one new entry plus the per-frame cache sync, in-process TestBackend",
                ratio(|s| &s.incremental),
            ),
        ));
    }
    rows
}

/// Reads a copy of the user's metrics index, so the real file is never opened for writing and no
/// catch-up runs: the numbers are the calls the index held at the last `frank usage` or `frank ttft`.
pub(super) fn provider_rows(ctx: &Ctx, setup: &Setup) -> anyhow::Result<Vec<Row>> {
    let source = setup.index_location().path()?;
    ensure!(source.exists(), "no metrics index at {}", source.display());
    let dir = ctx.scratch.join("model-calls");
    fs::create_dir_all(&dir)?;
    let copy = dir.join("metrics.sqlite");
    fs::copy(&source, &copy)?;
    for suffix in ["-wal", "-shm"] {
        let mut from = source.clone().into_os_string();
        from.push(suffix);
        let mut to = copy.clone().into_os_string();
        to.push(suffix);
        if Path::new(&from).exists() {
            fs::copy(&from, &to)?;
        }
    }
    let busy_timeout_ms = setup
        .loaded
        .settings
        .get::<frank_settings::metrics::MetricsSettings>()
        .busy_timeout_ms;
    let conn = index::open(&copy, busy_timeout_ms)?;
    metrics::ensure_generation(&conn)?;
    let filter = Filter {
        outcome: Some("ok".to_owned()),
        ..Filter::default()
    };
    let report = metrics::report(&conn, &filter, Some(GroupBy::Provider), true)?;
    let mut rows = Vec::new();
    for group in report.groups {
        let provider = group.key.unwrap_or_else(|| "?".to_owned());
        let calls = group.totals.calls;
        let measures = [
            (
                format!("time to first token p50 {provider}"),
                Unit::Ms,
                group.totals.ttft_ms.map(|value| value as f64),
                format!(
                    "provider response: client-stamped request start to first token (network, queue and prefill), p50 of {calls} calls"
                ),
            ),
            (
                format!("total latency p50 {provider}"),
                Unit::Ms,
                group.totals.latency_ms.map(|value| value as f64),
                format!(
                    "provider response: request start to done, so it scales with output length; p50 of {calls} calls"
                ),
            ),
            (
                format!("output tok/s {provider}"),
                Unit::TokPerSec,
                group.totals.tok_per_sec,
                format!(
                    "provider generation speed including time to first token: total output tokens over total request time of {calls} calls"
                ),
            ),
        ];
        for (name, unit, value, limiter) in measures {
            rows.push(match value {
                Some(value) => {
                    Row::from_samples(Part::ModelCalls, name, unit, vec![value], limiter)
                }
                None => Row::skipped(
                    Part::ModelCalls,
                    name,
                    format!("none of {calls} calls carries the stamps or token counts it needs"),
                ),
            });
        }
    }
    Ok(rows)
}
