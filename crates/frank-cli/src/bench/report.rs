//! The bench report: the printed table, the JSON, and the append-only trend file.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;

use chrono::Utc;
use serde::Serialize;

use super::{Ctx, Row, Unit};

/// The trend file under the agent dir. One line per measurement per run, tab separated.
pub const TSV_NAME: &str = "bench.tsv";
const TSV_HEADER: &str = "run_ts\tversion\tpart\tname\tunit\tmedian\tmin\tmax\tsamples\tlimiter";
const SLOWEST: usize = 5;

#[derive(Debug, Serialize)]
pub struct Report {
    pub run_ts: String,
    pub version: String,
    /// The 1-minute load average when the run started. None when the probe fails.
    pub load1: Option<f64>,
    pub runs: usize,
    pub rows: Vec<Row>,
    /// Names of the slowest measured `ms` rows, slowest first.
    pub slowest: Vec<String>,
}

impl Report {
    pub fn new(ctx: &Ctx, rows: Vec<Row>, load1: Option<f64>) -> Self {
        let version = std::process::Command::new(&ctx.binary)
            .arg("--version")
            .output()
            .map_or_else(
                |_| "unknown".to_owned(),
                |out| String::from_utf8_lossy(&out.stdout).trim().to_owned(),
            );
        let mut ranked: Vec<&Row> = rows
            .iter()
            .filter(|row| row.unit == Unit::Ms && row.samples > 0)
            .collect();
        ranked.sort_by(|a, b| b.value.total_cmp(&a.value));
        let slowest = ranked
            .iter()
            .take(SLOWEST)
            .map(|row| format!("{}: {}", row.part.label(), row.name))
            .collect();
        Self {
            run_ts: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            version,
            load1,
            runs: ctx.runs,
            rows,
            slowest,
        }
    }

    pub fn json_text(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).unwrap_or_default();
        text.push('\n');
        text
    }
}

fn number(value: f64) -> String {
    if value.is_nan() {
        "-".to_owned()
    } else if value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

pub fn table_text(report: &Report) -> String {
    let mut out = String::new();
    let load1 = report
        .load1
        .map_or_else(|| "-".to_owned(), |load| format!("{load:.2}"));
    let _ = writeln!(
        out,
        "frank bench  {}  {}  load1 {}  ({} samples per timed command)",
        report.version, report.run_ts, load1, report.runs
    );
    let name_width = report
        .rows
        .iter()
        .map(|row| row.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    let _ = writeln!(
        out,
        "{:<14} {:<name_width$} {:>9} {:>9} {:>9} {:>3}  limiter",
        "part", "name", "median", "min", "max", "n"
    );
    for row in &report.rows {
        let _ = writeln!(
            out,
            "{:<14} {:<name_width$} {:>9} {:>9} {:>9} {:>3}  {}",
            row.part.label(),
            row.name,
            if row.samples == 0 {
                "-".to_owned()
            } else {
                format!("{} {}", number(row.value), row.unit.label())
            },
            number(row.min),
            number(row.max),
            row.samples,
            row.limiter
        );
    }
    let _ = writeln!(out, "\nslowest {SLOWEST}:");
    for (rank, name) in report.slowest.iter().enumerate() {
        let _ = writeln!(out, "  {}. {name}", rank + 1);
    }
    out
}

fn tsv_field(text: &str) -> String {
    text.replace(['\t', '\n'], " ")
}

/// Appends this run's rows to `<agent_dir>/bench.tsv`, writing the header when the file is new.
pub fn append_tsv(agent_dir: &Path, report: &Report) -> anyhow::Result<()> {
    let path = agent_dir.join(TSV_NAME);
    let fresh = !path.exists();
    std::fs::create_dir_all(agent_dir)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let mut text = String::new();
    if fresh {
        text.push_str(TSV_HEADER);
        text.push('\n');
    }
    for row in &report.rows {
        let _ = writeln!(
            text,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            report.run_ts,
            tsv_field(&report.version),
            row.part.label(),
            tsv_field(&row.name),
            row.unit.label(),
            number(row.value),
            number(row.min),
            number(row.max),
            row.samples,
            tsv_field(&row.limiter)
        );
    }
    file.write_all(text.as_bytes())?;
    Ok(())
}
