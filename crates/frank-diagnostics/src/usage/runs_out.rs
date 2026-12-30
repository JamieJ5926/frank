use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use frank_archive::metrics::forecast::{self, Axis, Forecast, Outlook, Subject};
use frank_archive::session_archive::Connection;
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::status::Status;
use frank_rpc::daemon::DaemonPaths;
use frank_rpc::lane_client::{CallError, Connector, call_until};
use frank_rpc::protocol::{ForecastRow, ServerMsg};
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::panel::PanelSettings;
use frank_settings::providers::AccountsSettings;
use frank_settings::rpc::RpcSettings;

/// The forecast rows `frank usage` prints, and the lookback in milliseconds their rates cover.
/// The daily and refill rows appear only when `lanes` sets a cap above zero.
pub(super) fn forecasts(
    setup: &Setup,
    conn: &Connection,
    now_ms: i64,
) -> anyhow::Result<(Vec<Forecast>, i64)> {
    let accounts = setup.global_only.settings.get::<AccountsSettings>();
    let lookback_ms = i64::from(accounts.forecast_lookback_mins) * 60_000;
    let lanes = setup.loaded.settings.get::<LanesSettings>();
    let rows = forecast::forecast(
        conn,
        now_ms,
        lookback_ms,
        (lanes.daily_max_usd > 0.0).then_some(lanes.daily_max_usd),
        (lanes.refill_max_usd > 0.0).then_some(lanes.refill_max_usd),
        (lanes.refill_max_usage_percent > 0)
            .then_some(f64::from(lanes.refill_max_usage_percent)),
    )?;
    Ok((rows, lookback_ms))
}

/// The running capped lanes and capped lead trees the local daemon reports, as forecast rows in
/// the shape [`forecasts`] gives the archive caps. A machine with no daemon socket has none to
/// report; a daemon that does not answer within `panel.probeTimeoutMs` leaves a warning, and the
/// archive rows stay as they are.
pub(super) fn daemon_forecasts(
    setup: &Setup,
    now_ms: i64,
    warnings: &mut Vec<String>,
) -> Vec<Forecast> {
    let daemon = setup.global_only.settings.get::<DaemonSettings>();
    let paths = match DaemonPaths::resolve(&daemon.dir, &setup.agent_dir) {
        Ok(paths) => paths,
        Err(error) => {
            warnings.push(format!("frank: no daemon forecast: {error}"));
            return Vec::new();
        }
    };
    let socket = paths.socket();
    if !socket.exists() {
        return Vec::new();
    }
    let panel = setup.global_only.settings.get::<PanelSettings>();
    let rpc = setup.loaded.settings.get::<RpcSettings>();
    let connector = Connector::Local(socket);
    // One deadline covers the daemon's hello and its answer together, so a silent socket costs at
    // most `panel.probeTimeoutMs`.
    let limit = Duration::from_millis(panel.probe_timeout_ms);
    match call_until(
        &connector,
        Op::Status(Status {}),
        Instant::now() + limit,
        limit,
        rpc.reply_max_bytes,
    ) {
        Ok(ServerMsg::DaemonStatus { status, .. }) => status
            .forecast
            .iter()
            .filter_map(|row| daemon_row(row, now_ms))
            .collect(),
        Ok(_) => Vec::new(),
        Err(error @ CallError::NoAnswer { .. }) => {
            warnings.push(format!(
                "frank: no daemon forecast: the daemon did not answer: {error}"
            ));
            Vec::new()
        }
        Err(error) => {
            warnings.push(format!("frank: no daemon forecast: {error}"));
            Vec::new()
        }
    }
}

/// One daemon forecast row as the archive [`Forecast`] the report prints. `kind` is `"lane"` for
/// a running capped lane and `"tree"` for a capped lead's tree; any other `kind` is skipped.
/// The wire counts micro-dollars and seconds; the report counts dollars and milliseconds. The
/// daemon keeps only running totals, so a zero rate reads as no rate.
fn daemon_row(row: &ForecastRow, now_ms: i64) -> Option<Forecast> {
    let subject = match row.kind.as_str() {
        "lane" => Subject::Lane { id: row.id.clone() },
        "tree" => Subject::Tree { root: row.id.clone() },
        _ => return None,
    };
    let usd = |micros: u64| micros as f64 / 1_000_000.0;
    let per_hour =
        (row.rate_usd_micros_per_hour > 0).then(|| usd(row.rate_usd_micros_per_hour));
    let mut forecast = forecast::cap_forecast(
        subject,
        usd(row.cap_usd_micros),
        usd(row.spent_usd_micros),
        per_hour,
        now_ms,
    );
    if let Some(secs) = row.runs_out_secs {
        forecast.runs_out_ms = Some(
            now_ms.saturating_add(i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX)),
        );
    }
    Some(forecast)
}

/// The `Runs out` block: a header naming the lookback the rates cover, then one line per forecast
/// row. With no stored window row the header says so instead, and any balance or spend lines
/// still follow.
pub(super) fn runs_out_lines(
    rows: &[Forecast],
    lookback_ms: i64,
    names: &BTreeMap<String, String>,
) -> String {
    let has_window = rows.iter().any(|row| matches!(row.subject, Subject::Window { .. }));
    let mut out = if has_window {
        format!("Runs out ({} rate)\n", lookback_label(lookback_ms))
    } else {
        "Runs out: no stored windows\n".to_owned()
    };
    for row in rows {
        out.push_str(&row_line(row, names));
        out.push('\n');
    }
    out
}

/// The lookback as whole hours from six up, else as minutes.
fn lookback_label(lookback_ms: i64) -> String {
    if lookback_ms >= 6 * 3_600_000 && lookback_ms % 3_600_000 == 0 {
        format!("{}h", lookback_ms / 3_600_000)
    } else {
        format!("{}m", lookback_ms / 60_000)
    }
}

fn row_line(row: &Forecast, names: &BTreeMap<String, String>) -> String {
    let subject = match &row.subject {
        Subject::Window { account, window_id } => {
            format!("{} {window_id}", frank_archive::accounts::shown_account(names, account))
        }
        Subject::Balance { account, provider, unit } => {
            format!("{} {provider} {unit}", frank_archive::accounts::shown_account(names, account))
        }
        Subject::Daily => "daily spend".to_owned(),
        Subject::Refill => "refill spend".to_owned(),
        Subject::Lane { id } => format!("lane {id}"),
        Subject::Tree { root } => format!("tree {root}"),
    };
    let amount = match row.axis {
        Axis::UsagePercent => format!("{:.1}%", row.used),
        Axis::Usd => match &row.subject {
            Subject::Balance { .. } => format!("${:.2} left", row.limit),
            _ => format!("${:.2} of ${:.2}", row.used, row.limit),
        },
    };
    let rate = match row.per_hour {
        Some(rate) if rate > 0.0 => match row.axis {
            Axis::UsagePercent => format!("+{rate:.2}%/h"),
            Axis::Usd => format!("+${rate:.2}/h"),
        },
        _ => "no rate".to_owned(),
    };
    let mut outcome = match row.outlook {
        Outlook::Out => "out now".to_owned(),
        Outlook::ResetsFirst => "resets first".to_owned(),
        Outlook::Flat => "flat".to_owned(),
        Outlook::Unknown => match &row.subject {
            Subject::Balance { .. } => "unknown: no balance history".to_owned(),
            Subject::Window { .. } => "unknown".to_owned(),
            Subject::Lane { .. } | Subject::Tree { .. } => "unknown: no spend history".to_owned(),
            _ => "unpriced".to_owned(),
        },
        Outlook::RunsOut => format!("out ~{}", time_text(row.runs_out_ms)),
    };
    if let Some(reset) = row.resets_ms {
        outcome.push_str(&format!(" (resets {})", time_text(Some(reset))));
    }
    let mut line = format!("  {subject}  {amount}  {rate}  {outcome}");
    if matches!(row.subject, Subject::Window { .. })
        && let Some(api) = row.api_usd
    {
        line.push_str(&format!(" api ${api:.2}"));
    }
    line
}

/// A forecast time as `YYYY-MM-DD HH:MM UTC`, or `unknown` when absent or out of range.
fn time_text(ms: Option<i64>) -> String {
    ms.and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(|at| at.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "unknown".to_owned())
}
