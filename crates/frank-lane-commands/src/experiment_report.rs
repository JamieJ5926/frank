//! `frank experiment report`: how the arms of an experiment compare, over the lane rows the daemon
//! holds. A lane that has not settled is counted as running and enters no share and no median.

use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;

use frank_daemon_control::daemon_out;
use frank_rpc::protocol::LaneRow;
use frank_tui::table::{self, Align};
use frank_tui_chat::chat::FooterLook;
use frank_tui_chat::chat::footer::usd_text;
use frank_types::LaneState;
use serde::Serialize;

use crate::chat_view::ChatView;
use crate::lane_cmd::{encode_error, lanes_of, load_setup, waited_state};
use crate::lane_out::LaneExit;

/// One playbook and arm of an experiment, as `--json` prints it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ArmReport<'a> {
    experiment: &'a str,
    /// Null for lanes whose brief named no playbook.
    playbook: Option<&'a str>,
    /// Null for lanes spawned with an experiment and no arm.
    arm: Option<&'a str>,
    /// The arm's n: the lanes that ended, in any state.
    settled: usize,
    /// The lanes that have not ended. No other number here counts them.
    running: usize,
    completed: usize,
    /// `completed` over `settled`, 0 to 1. Null while no lane has settled.
    completed_share: Option<f64>,
    /// Over the settled lanes that have a cost. Null when none has.
    median_cost_micros: Option<u64>,
    /// The settled lanes with no cost on their row.
    cost_missing: usize,
    /// Over the settled lanes that have a start and an end. Null when none has.
    median_wall_secs: Option<u64>,
    /// The settled lanes with no start or no end on their row.
    wall_missing: usize,
}

/// The middle value, or the mean of the middle two rounded down. `None` for no values.
fn median(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    let upper = *values.get(values.len() / 2)?;
    if values.len() % 2 == 1 {
        return Some(upper);
    }
    let lower = values[values.len() / 2 - 1];
    Some(lower + (upper - lower) / 2)
}

/// One row per experiment, playbook and arm, in that order. `only` keeps one experiment.
fn arm_reports<'a>(lanes: &'a [LaneRow], only: Option<&str>) -> Vec<ArmReport<'a>> {
    let mut groups: BTreeMap<(&str, Option<&str>, Option<&str>), Vec<&LaneRow>> = BTreeMap::new();
    for row in lanes {
        let Some(experiment) = row.experiment.as_deref() else {
            continue;
        };
        if only.is_none_or(|name| name == experiment) {
            groups
                .entry((experiment, row.playbook.as_deref(), row.arm.as_deref()))
                .or_default()
                .push(row);
        }
    }
    groups
        .into_iter()
        .map(|((experiment, playbook, arm), rows)| {
            let total = rows.len();
            let ended: Vec<&LaneRow> = rows
                .into_iter()
                .filter(|row| waited_state(row).is_settled())
                .collect();
            let settled = ended.len();
            let completed = ended
                .iter()
                .filter(|row| row.state == LaneState::Completed)
                .count();
            let costs: Vec<u64> = ended.iter().filter_map(|row| row.cost_micros).collect();
            let walls: Vec<u64> = ended
                .iter()
                .filter_map(|row| Some(row.end?.saturating_sub(row.start?)))
                .collect();
            ArmReport {
                experiment,
                playbook,
                arm,
                settled,
                running: total - settled,
                completed,
                completed_share: (settled > 0).then(|| completed as f64 / settled as f64),
                cost_missing: settled - costs.len(),
                median_cost_micros: median(costs),
                wall_missing: settled - walls.len(),
                median_wall_secs: median(walls),
            }
        })
        .collect()
}

/// The refusal for a `name` that neither a lane nor an `[experiments.NAME]` table carries.
fn unknown_name<'a>(
    name: &str,
    lanes: &'a [LaneRow],
    configured: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let known: BTreeSet<&str> = lanes
        .iter()
        .filter_map(|row| row.experiment.as_deref())
        .chain(configured)
        .collect();
    if known.contains(name) {
        return None;
    }
    if known.is_empty() {
        return Some(format!("unknown experiment {name:?}; no experiment is known"));
    }
    let known: Vec<&str> = known.into_iter().collect();
    Some(format!(
        "unknown experiment {name:?}; known experiments: {}",
        known.join(", ")
    ))
}

fn wall_text(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

/// A median cell: the value and how many settled lanes had none, `missing` when all of them had
/// none, and `-` while no lane has settled.
fn median_cell(value: Option<String>, missing: usize, settled: usize) -> String {
    match value {
        Some(value) if missing > 0 => format!("{value} ({missing} missing)"),
        Some(value) => value,
        None if settled > 0 => "missing".to_owned(),
        None => "-".to_owned(),
    }
}

fn report_lines(reports: &[ArmReport<'_>], look: &FooterLook) -> Vec<String> {
    let mut rows = vec![
        [
            "experiment",
            "playbook",
            "arm",
            "settled",
            "running",
            "completed",
            "median cost",
            "median wall",
        ]
        .map(str::to_owned)
        .to_vec(),
    ];
    for report in reports {
        let cost = report.median_cost_micros.map(|micros| {
            i64::try_from(micros)
                .ok()
                .and_then(|micros| micros.checked_mul(1000))
                .map_or_else(|| "n/a".to_owned(), |nano| usd_text(nano, look))
        });
        rows.push(vec![
            report.experiment.to_owned(),
            report.playbook.unwrap_or("-").to_owned(),
            report.arm.unwrap_or("-").to_owned(),
            report.settled.to_string(),
            report.running.to_string(),
            // Truncated, not rounded: 199 of 200 reads 99%, never 100%.
            (report.completed * 100)
                .checked_div(report.settled)
                .map_or_else(|| "-".to_owned(), |share| format!("{share}%")),
            median_cell(cost, report.cost_missing, report.settled),
            median_cell(
                report.median_wall_secs.map(wall_text),
                report.wall_missing,
                report.settled,
            ),
        ]);
    }
    let aligns = [
        Align::Left,
        Align::Left,
        Align::Left,
        Align::Right,
        Align::Right,
        Align::Right,
        Align::Right,
        Align::Right,
    ];
    table::lines(&rows, &aligns)
}

/// `frank experiment report [NAME]`: one row per playbook and arm, or the rows as one JSON array.
/// A name no lane and no `[experiments.NAME]` table carries exits 2 and lists the known ones.
pub async fn report(
    trust_override: Option<bool>,
    chat: &dyn ChatView,
    name: Option<&str>,
    json: bool,
) -> ExitCode {
    let setup = match load_setup(trust_override) {
        Ok(setup) => setup,
        Err(code) => return code,
    };
    let lanes = match lanes_of(&setup).await {
        Ok(lanes) => lanes,
        Err(code) => return code,
    };
    let configured = setup.loaded.settings.experiments.keys().map(String::as_str);
    if let Some(refusal) = name.and_then(|name| unknown_name(name, &lanes, configured)) {
        eprintln!("frank: {refusal}");
        return LaneExit::Usage.into();
    }
    let reports = arm_reports(&lanes, name);
    let written = if json {
        match serde_json::to_string(&reports) {
            Ok(text) => daemon_out::line(text),
            Err(error) => return encode_error("experiment report", error),
        }
    } else if reports.is_empty() {
        daemon_out::line(match name {
            Some(name) => format!("the daemon holds no lane of experiment {name}"),
            None => "the daemon holds no lane of an experiment".to_owned(),
        })
    } else {
        report_lines(&reports, &chat.cost_look(&setup))
            .into_iter()
            .try_for_each(daemon_out::line)
            .and_then(|()| {
                daemon_out::line("Lanes the daemon has moved to its archive are not counted.")
            })
    };
    daemon_out::code(written, ExitCode::SUCCESS)
}
