// Source: none (new code)

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use frank_archive::index::Location;
use frank_archive::metrics::recent::{RelayedCall, recent_relayed_calls};
use frank_model_proxy::proxy::ProxySetup;
use frank_runtime::runtime::setup::{Setup, print_warnings};
use frank_settings::metrics::MetricsSettings;
use frank_settings::providers::AccountsSettings;

use super::exit_code;
use crate::proxy_args::ProxyArgs;

pub(crate) async fn run(args: &ProxyArgs, trust_override: Option<bool>) -> ExitCode {
    if args.rows {
        return print_rows().await;
    }
    let setup = match Setup::load(trust_override) {
        Ok(setup) => setup,
        Err(error) => return exit_code(Err::<(), _>(error)),
    };
    let cooldown = setup
        .global_only
        .settings
        .get::<AccountsSettings>()
        .cooldown_policy();
    let proxy = ProxySetup {
        agent_dir: &setup.agent_dir,
        settings: &setup.loaded.settings,
        auth_dir: setup.loaded.settings.auth_dir.as_deref(),
        cooldown,
        disabled_providers: &setup.loaded.settings.disabled_providers,
    };
    exit_code(frank_model_proxy::proxy::run(&proxy, &print_warnings))
}

/// Columns of the `--rows` table, in print order.
const COLUMNS: usize = 9;

/// The newest relayed calls `--rows` reads from the metrics index: the proxy ring's own cap.
const RELAYED_ROW_CAP: usize = 200;

/// `frank proxy --rows`: prints the running proxy's recent calls merged with the calls peer machines
/// made through this machine's relay, oldest first. It reads the agent dir's endpoint file and asks
/// the running proxy, and reads the metrics index read-only; it loads no accounts, creates no file
/// and binds nothing. With no proxy running, the relayed calls alone are printed.
async fn print_rows() -> ExitCode {
    let app = match frank_config::app::load(|_| Ok(())) {
        Ok(app) => app,
        Err(error) => return exit_code(Err::<(), _>(error)),
    };
    let agent_dir = match frank_config::app::process_agent_dir(&app) {
        Ok(agent_dir) => agent_dir,
        Err(error) => return exit_code(Err::<(), _>(error)),
    };
    let relayed = relayed_rows(&agent_dir);
    let ring = frank_runtime::panel::fetch_proxy_rows(&agent_dir).await;
    if ring.is_none() && relayed.is_empty() {
        return exit_code(Err("no running proxy answered"));
    }
    // Each line keeps its time so the two sources merge oldest first.
    let mut lines: Vec<(i64, [String; COLUMNS])> = Vec::new();
    if let Some(view) = &ring {
        lines.extend(view.rows.iter().map(|row| {
            let at = i64::try_from(row.at_ms).unwrap_or(i64::MAX);
            (
                at,
                [
                    utc_time(at),
                    row.provider.clone(),
                    row.model.clone(),
                    dash(),
                    dash(),
                    row.status.map_or_else(dash, |status| status.to_string()),
                    row.latency_ms.to_string(),
                    row.tokens.map_or_else(dash, |tokens| tokens.to_string()),
                    row.error.clone().unwrap_or_else(dash),
                ],
            )
        }));
    }
    // `relayed_rows` is newest first; the ring is oldest first.
    lines.extend(relayed.iter().rev().map(|row| {
        (
            row.at_ms,
            [
                utc_time(row.at_ms),
                row.provider.clone(),
                row.model.clone(),
                row.machine.clone(),
                row.lane.clone().unwrap_or_else(dash),
                row.http_status
                    .map_or_else(dash, |status| status.to_string()),
                row.latency_ms.map_or_else(dash, |ms| ms.to_string()),
                row.tokens.map_or_else(dash, |tokens| tokens.to_string()),
                row.error_class.clone().unwrap_or_else(dash),
            ],
        )
    }));
    if lines.is_empty() {
        let _ = writeln!(std::io::stdout(), "No recent proxy calls.");
        return ExitCode::SUCCESS;
    }
    lines.sort_by_key(|(at, _)| *at);
    let cells: Vec<[String; COLUMNS]> = lines.into_iter().map(|(_, cells)| cells).collect();
    let header = [
        "TIME (UTC)",
        "PROVIDER",
        "MODEL",
        "MACHINE",
        "LANE",
        "STATUS",
        "LATENCY (ms)",
        "TOKENS",
        "ERROR",
    ];
    let mut widths = header.map(|cell| cell.chars().count());
    for row in &cells {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut text = table_line(&header, &widths);
    for row in &cells {
        text.push_str(&table_line(row, &widths));
    }
    let _ = std::io::stdout().write_all(text.as_bytes());
    ExitCode::SUCCESS
}

/// One table line: each cell padded to its column width, two spaces between cells, and the last
/// cell left unpadded.
fn table_line<S: AsRef<str>>(cells: &[S; COLUMNS], widths: &[usize; COLUMNS]) -> String {
    let mut line = String::new();
    for (index, (cell, &width)) in cells.iter().zip(widths).enumerate() {
        if index > 0 {
            line.push_str("  ");
        }
        let cell = cell.as_ref();
        line.push_str(cell);
        if index + 1 < COLUMNS {
            line.push_str(&" ".repeat(width - cell.chars().count()));
        }
    }
    line.push('\n');
    line
}

/// The newest relayed calls in this agent dir's metrics index, newest first. An index that does not
/// exist, or metrics turned off, has none. An index that cannot be read is named on stderr and
/// counts as none, so the proxy's own rows still print.
fn relayed_rows(agent_dir: &Path) -> Vec<RelayedCall> {
    match read_relayed_rows(agent_dir) {
        Ok(rows) => rows,
        Err(error) => {
            let _ = writeln!(
                std::io::stderr(),
                "frank: relayed calls not read: {error:#}"
            );
            Vec::new()
        }
    }
}

fn read_relayed_rows(agent_dir: &Path) -> anyhow::Result<Vec<RelayedCall>> {
    // Both keys that name the index are global-layer only, so the project layer is not read.
    let global = frank_settings::load(&agent_dir.join(frank_settings::FILE), Path::new(""), false)?;
    if !global.settings.get::<MetricsSettings>().enabled {
        return Ok(Vec::new());
    }
    let Some(store) = Location::of(agent_dir, &global.settings).open_read_only()? else {
        return Ok(Vec::new());
    };
    recent_relayed_calls(&store.conn, RELAYED_ROW_CAP)
}

/// `HH:MM:SS` in UTC for an epoch-millisecond stamp; `-` when chrono cannot place it.
fn utc_time(at_ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(at_ms)
        .map_or_else(dash, |at| at.format("%H:%M:%S").to_string())
}

fn dash() -> String {
    "-".to_owned()
}
