use std::collections::BTreeMap;
use std::path::Path;

use chrono::Utc;
use frank_archive::metrics::{self, Group, GroupBy, Report, TimingStat, Totals};
use frank_runtime::runtime::setup::Setup;
use frank_settings::metrics::MetricsSettings;

use crate::usage::{self, TimeBound};

/// The `frank ttft` flags. The CLI parses them. `run` trusts them.
#[derive(Debug)]
pub struct Request {
    pub since: Option<TimeBound>,
    /// Exact id match on the coalesced served-or-requested model.
    pub model: Option<String>,
    pub json: bool,
}

struct Row {
    model: String,
    calls: u64,
    p50_ttft_ms: Option<u64>,
    mean_ttft_ms: Option<u64>,
}

/// Prints the `frank ttft` report. Skipped-session warnings go to stderr first.
pub fn run(
    request: &Request,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
) -> anyhow::Result<()> {
    let mut warnings = Vec::new();
    let text = render(request, session_dir, trust_override, &mut warnings);
    for warning in &warnings {
        eprintln!("{warning}");
    }
    print!("{}", text?);
    Ok(())
}

fn render(
    request: &Request,
    session_dir: Option<&Path>,
    trust_override: Option<bool>,
    warnings: &mut Vec<String>,
) -> anyhow::Result<String> {
    let setup = Setup::load(trust_override)?;
    if !setup.loaded.settings.get::<MetricsSettings>().enabled {
        return Ok("The metrics index is disabled (metrics.enabled = false).\n".to_owned());
    }
    let now = Utc::now();
    let filter = usage::filter(
        &usage::Request {
            since: request.since,
            model: request.model.clone(),
            ..usage::Request::default()
        },
        now,
    )?;
    let root = setup.sessions_root(session_dir)?;
    let frank_archive::index::Store { conn, notes } = setup.index_location().open()?;
    warnings.extend(notes.into_iter().map(|note| format!("frank: {note}")));
    metrics::ensure_generation(&conn)?;
    let caught_up = frank_archive::index::catch_up(
        &conn,
        &root,
        setup.index_parts(),
        chrono::Utc::now().timestamp_millis(),
        frank_archive::index::UNBOUNDED,
    )?;
    warnings.extend(
        caught_up
            .warnings
            .into_iter()
            .map(|warning| format!("frank: skipping {warning}")),
    );
    let by = Some(GroupBy::Model);
    let mean = metrics::report(&conn, &filter, by, false)?;
    let p50 = metrics::report(&conn, &filter, by, true)?;
    let rows = join(&mean, &p50);
    Ok(if request.json {
        json_text(&rows)
    } else {
        table_text(&rows)
    })
}

/// Full outer join on the group key. `calls` and the mean come from the rollup read when that
/// read actually computed a mean. An empty `--model` forces both reads onto the call rows, and a
/// p50 must not be printed under `mean_ttft`.
fn join(mean: &Report, p50: &Report) -> Vec<Row> {
    let mut rows: BTreeMap<Option<String>, Row> = BTreeMap::new();
    for group in &mean.groups {
        rows.insert(
            group.key.clone(),
            row_from(group, mean_ms(&group.totals), None),
        );
    }
    for group in &p50.groups {
        rows.entry(group.key.clone())
            .and_modify(|row| row.p50_ttft_ms = group.totals.ttft_ms)
            .or_insert_with(|| row_from(group, None, group.totals.ttft_ms));
    }
    rows.into_values().collect()
}

fn row_from(group: &Group, mean_ttft_ms: Option<u64>, p50_ttft_ms: Option<u64>) -> Row {
    Row {
        model: group.key.clone().unwrap_or_else(|| "?".to_owned()),
        calls: group.totals.calls,
        p50_ttft_ms,
        mean_ttft_ms,
    }
}

fn mean_ms(totals: &Totals) -> Option<u64> {
    match totals.timing {
        TimingStat::Mean => totals.ttft_ms,
        TimingStat::P50 => None,
    }
}

fn table_text(rows: &[Row]) -> String {
    let mut text = String::from("model  calls  p50_ttft  mean_ttft\n");
    for row in rows {
        text.push_str(&format!(
            "{}  {}  {}  {}\n",
            row.model,
            row.calls,
            usage::ms_cell(row.p50_ttft_ms),
            usage::ms_cell(row.mean_ttft_ms),
        ));
    }
    if rows.is_empty() {
        text.push_str("no calls\n");
    }
    text
}

fn json_text(rows: &[Row]) -> String {
    let value = serde_json::Value::Array(
        rows.iter()
            .map(|row| {
                serde_json::json!({
                    "model": row.model,
                    "calls": row.calls,
                    "p50_ttft_ms": row.p50_ttft_ms,
                    "mean_ttft_ms": row.mean_ttft_ms,
                })
            })
            .collect(),
    );
    format!("{value}\n")
}
