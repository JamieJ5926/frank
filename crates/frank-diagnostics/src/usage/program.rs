//! What `frank usage --units`, `--builds` and `--landings` print, rendered from the program tables
//! the metrics crate imported beside the call rows.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use frank_archive::metrics::program::{self, ProgramIndex};
use frank_archive::session_archive::{BAKE_LABEL_PATTERN, Stats, nearest_rank, stats};
use frank_types::Cost;

use crate::table::{Align, Table};

/// Which table the command prints. `Lanes` and `Issues` read the session archive, not the program index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Units,
    Builds,
    Landings,
    Lanes,
    Issues,
}

impl View {
    pub fn name(self) -> &'static str {
        match self {
            View::Units => "units",
            View::Builds => "builds",
            View::Landings => "landings",
            View::Lanes => "lanes",
            View::Issues => "issues",
        }
    }
}

/// `view` as text, or as one JSON object when `json`. A unit view ends with the lane spend beside
/// it, so a unit's verdict and its agents' cost sit in one report.
pub fn text<T: Table>(view: View, index: &ProgramIndex, json: bool) -> anyhow::Result<String> {
    if json {
        return json_text(view, index);
    }
    let mut text = match view {
        View::Units => units_text::<T>(index),
        View::Builds => builds_text::<T>(index),
        View::Landings => landings_text::<T>(index),
        View::Lanes | View::Issues => {
            anyhow::bail!(
                "--{} reads the session archive, not the program index",
                view.name()
            )
        }
    };
    if view == View::Units
        && let Some(line) = spend_line(index.spend)
    {
        text.push_str(&line);
        text.push('\n');
    }
    Ok(text)
}

/// One row per unit: the stack it belongs to, its state, the commit it landed as, and what the
/// ledger judged it.
fn units_text<T: Table>(index: &ProgramIndex) -> String {
    let mut cells = vec![vec![
        "unit".to_owned(),
        "stack".to_owned(),
        "state".to_owned(),
        "sha".to_owned(),
        "pr".to_owned(),
        "verdict".to_owned(),
        "builds".to_owned(),
        "secs".to_owned(),
    ]];
    for unit in &index.units {
        cells.push(vec![
            unit.id.clone(),
            dash(&unit.stack),
            dash(&unit.state),
            unit.sha.clone().unwrap_or_else(|| "-".to_owned()),
            unit.pr.clone().unwrap_or_else(|| "-".to_owned()),
            unit.verdict.clone().unwrap_or_else(|| "-".to_owned()),
            unit.builds.to_string(),
            unit.seconds
                .map_or_else(|| "-".to_owned(), |seconds| format!("{seconds:.1}")),
        ]);
    }
    let mut text = table_block::<T>(cells);
    if index.units.is_empty() {
        text.push_str(
            "No unit rows: the program store holds no units.tsv, or program.store is unset.\n",
        );
    }
    text
}

/// One row per build the program measured.
fn builds_text<T: Table>(index: &ProgramIndex) -> String {
    let mut cells = vec![vec![
        "unit".to_owned(),
        "profile".to_owned(),
        "ts".to_owned(),
        "seconds".to_owned(),
        "bytes".to_owned(),
    ]];
    for build in &index.builds {
        cells.push(vec![
            build.unit.clone(),
            dash(&build.profile),
            build.ts.clone(),
            build
                .seconds
                .map_or_else(|| "-".to_owned(), |seconds| format!("{seconds:.1}")),
            build
                .bytes
                .map_or_else(|| "-".to_owned(), |bytes| bytes.to_string()),
        ]);
    }
    let mut text = table_block::<T>(cells);
    if index.builds.is_empty() {
        text.push_str("No build rows: the agent data dir holds no builds.tsv with a hold yet.\n");
    }
    text
}

/// One row per `land/*` tag.
fn landings_text<T: Table>(index: &ProgramIndex) -> String {
    let mut cells = vec![vec![
        "tag".to_owned(),
        "sha".to_owned(),
        "date".to_owned(),
        "units".to_owned(),
    ]];
    for landing in &index.landings {
        cells.push(vec![
            landing.tag.clone(),
            landing.sha.clone(),
            landing.ts.clone().unwrap_or_else(|| "-".to_owned()),
            if landing.units.is_empty() {
                "-".to_owned()
            } else {
                landing.units.join(",")
            },
        ]);
    }
    let mut text = table_block::<T>(cells);
    if index.landings.is_empty() {
        text.push_str("No landings: the repo holds no `land/*` tag.\n");
    }
    text
}

/// What the lane rows of the call data add up to, so a unit view shows its agents' spend beside
/// its units. A store with no call row prints no line.
fn spend_line(spend: Option<program::SpendTotals>) -> Option<String> {
    let spend = spend?;
    let cost = match (spend.cost_nano, spend.unknown_cost) {
        (Some(cost), 0) => Cost(cost).to_string(),
        (Some(cost), unknown) => {
            format!("{} plus {unknown} call(s) of unknown cost", Cost(cost))
        }
        (None, _) => "cost unknown".to_owned(),
    };
    let tokens = spend
        .tokens
        .map_or_else(|| "?".to_owned(), |tokens| tokens.to_string());
    Some(format!(
        "spend: {} calls, {tokens} tokens, {cost} over {} lane(s)",
        spend.calls, spend.lanes
    ))
}

/// The table as column-aligned lines, each ending in a newline.
fn table_block<T: Table>(cells: Vec<Vec<String>>) -> String {
    let aligns = cells[0].iter().map(|_| Align::Left).collect::<Vec<_>>();
    let mut text = String::new();
    for line in T::lines(&cells, &aligns) {
        text.push_str(&line);
        text.push('\n');
    }
    text
}

/// One JSON object whose key is the view's name and whose value is its rows.
fn json_text(view: View, index: &ProgramIndex) -> anyhow::Result<String> {
    let body = match view {
        View::Lanes | View::Issues => {
            anyhow::bail!(
                "--{} reads the session archive, not the program index",
                view.name()
            )
        }
        View::Units => serde_json::json!({
            view.name(): index.units.iter().map(|unit| serde_json::json!({
                "unit": unit.id,
                "stack": unit.stack,
                "state": unit.state,
                "sha": unit.sha,
                "pr": unit.pr,
                "verdict": unit.verdict,
                "builds": unit.builds,
                "seconds": unit.seconds,
            })).collect::<Vec<_>>(),
        }),
        View::Builds => serde_json::json!({
            view.name(): index.builds.iter().map(|build| serde_json::json!({
                "unit": build.unit,
                "profile": build.profile,
                "ts": build.ts,
                "seconds": build.seconds,
                "bytes": build.bytes,
            })).collect::<Vec<_>>(),
        }),
        View::Landings => serde_json::json!({
            view.name(): index.landings.iter().map(|landing| serde_json::json!({
                "tag": landing.tag,
                "sha": landing.sha,
                "ts": landing.ts,
                "units": landing.units,
            })).collect::<Vec<_>>(),
        }),
    };
    serde_json::to_string_pretty(&body)
        .context("encoding the program view")
        .map(|text| format!("{text}\n"))
}

fn dash(text: &str) -> String {
    if text.is_empty() {
        "-".to_owned()
    } else {
        text.to_owned()
    }
}

/// The `lane_runs` columns `frank usage --lanes` groups by, in the order the table prints them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LaneKey {
    /// The lane id, the table's primary key, so its groups hold one run each.
    Lane,
    /// The `seat` column, named `role` in the output.
    Role,
    Seat,
    Playbook,
    Model,
    /// The setup the run named. NULL when it ran on the default one or none was recorded.
    Profile,
}

impl LaneKey {
    fn name(self) -> &'static str {
        match self {
            LaneKey::Lane => "lane",
            LaneKey::Role => "role",
            LaneKey::Seat => "seat",
            LaneKey::Playbook => "playbook",
            LaneKey::Model => "model",
            LaneKey::Profile => "profile",
        }
    }

    fn value(self, row: &LaneRow) -> Option<String> {
        match self {
            LaneKey::Lane => row.lane.clone(),
            LaneKey::Role | LaneKey::Seat => row.seat.clone(),
            LaneKey::Playbook => row.playbook.clone(),
            LaneKey::Model => row.model.clone(),
            LaneKey::Profile => row.profile.clone(),
        }
    }
}

/// The keys `--group-by` names, in table order. No name groups by model and playbook.
pub fn lane_keys(group_by: Option<&str>) -> anyhow::Result<Vec<LaneKey>> {
    let Some(names) = group_by else {
        return Ok(vec![LaneKey::Model, LaneKey::Playbook]);
    };
    let mut keys = Vec::new();
    for name in names.split(',') {
        keys.push(match name {
            "lane" => LaneKey::Lane,
            "role" => LaneKey::Role,
            "seat" => LaneKey::Seat,
            "playbook" => LaneKey::Playbook,
            "model" => LaneKey::Model,
            "profile" => LaneKey::Profile,
            _ => anyhow::bail!("--lanes groups by lane, role, seat, playbook, model or profile"),
        });
    }
    keys.sort();
    keys.dedup();
    Ok(keys)
}

/// True when every name `--group-by` names is a lane key other than `lane` and `model`, which the
/// call report groups by too. Such a `--group-by` with no view flag selects the lanes view.
pub fn is_lane_group(group_by: &str) -> bool {
    group_by
        .split(',')
        .all(|name| matches!(name, "role" | "seat" | "playbook" | "profile"))
}

/// `?1` and `?2` are the window, `?3` is [`BAKE_LABEL_PATTERN`]. A run with no label is not a bake-off run.
const LANE_ROWS_SQL: &str = "SELECT seat, playbook, model, total_tokens, cost_nano, wall_ms, cost_source, landed, state, output_tokens, model_time_ms, COALESCE(label LIKE ?3, 0), lane, profile FROM lane_runs WHERE (?1 IS NULL OR started_ms >= ?1) AND (?2 IS NULL OR started_ms < ?2)";

/// The `lane_runs` columns the lane statistics read.
struct LaneRow {
    seat: Option<String>,
    playbook: Option<String>,
    model: Option<String>,
    total_tokens: Option<i64>,
    cost_nano: Option<i64>,
    wall_ms: Option<i64>,
    cost_source: Option<String>,
    landed: i64,
    state: Option<String>,
    output_tokens: Option<i64>,
    model_time_ms: Option<i64>,
    bake_off: bool,
    lane: Option<String>,
    profile: Option<String>,
}

/// The lane runs of one group. A run with zero tokens is counted and left out of the statistics. A
/// run whose cost source is `unknown` is counted as unpriced and left out of the cost statistics: its
/// cost is not known, so it is not a zero to average.
#[derive(Default)]
struct LaneGroup {
    runs: i64,
    settled: i64,
    excluded: i64,
    unpriced: i64,
    landed: i64,
    priced_landed: i64,
    tokens: Vec<i64>,
    cost: Vec<i64>,
    wall: Vec<i64>,
    sources: BTreeSet<String>,
    output_tokens: u64,
    model_ms: u64,
}

impl LaneGroup {
    fn add(&mut self, row: &LaneRow) {
        self.runs += 1;
        self.landed += row.landed;
        // A landed run has settled, whatever its state column says (a run can land while its state is still unknown).
        if row.landed > 0
            || matches!(
                row.state.as_deref(),
                Some("completed" | "failed" | "cancelled" | "budget")
            )
        {
            self.settled += 1;
        }
        if row.total_tokens == Some(0) {
            self.excluded += 1;
            return;
        }
        if let (Some(output), Some(model_ms)) = (row.output_tokens, row.model_time_ms)
            && model_ms > 0
        {
            self.output_tokens += output as u64;
            self.model_ms += model_ms as u64;
        }
        if let Some(source) = &row.cost_source {
            self.sources.insert(source.clone());
        }
        if matches!(row.cost_source.as_deref(), Some("unknown" | "unpriced")) {
            self.unpriced += 1;
        } else {
            self.cost.extend(row.cost_nano);
            self.priced_landed += row.landed;
        }
        self.tokens.extend(row.total_tokens);
        self.wall.extend(row.wall_ms);
    }

    /// The one cost source when every run names the same one, `mixed` when several do, `unknown`
    /// when none does.
    fn cost_source(&self) -> &str {
        match self.sources.len() {
            0 => "unknown",
            1 => self.sources.iter().next().map_or("unknown", String::as_str),
            _ => "mixed",
        }
    }

    /// Landed runs over settled runs, `None` when no run settled.
    fn success_rate(&self) -> Option<f64> {
        (self.settled > 0).then(|| self.landed as f64 / self.settled as f64)
    }

    /// The p50 and p95 wall time in minutes, `None` when no run has a wall time.
    fn minutes(&self) -> Option<(f64, f64)> {
        let minute = |percent| nearest_rank(&self.wall, percent).map(|ms| ms as f64 / 60_000.0);
        Some((minute(50)?, minute(95)?))
    }

    /// The group's cost total over its priced landed runs, in nano dollars rounded; `None` when no
    /// priced run landed.
    fn cost_per_landed(&self) -> Option<i64> {
        let total = stats(&self.cost)?.total;
        (self.priced_landed > 0).then(|| (total as f64 / self.priced_landed as f64).round() as i64)
    }

    /// The group's output tokens per model second over the runs that report model time; `None` when none does.
    fn output_tps(&self) -> Option<f64> {
        frank_types::tokens_per_second(Some(self.output_tokens), Some(self.model_ms))
    }
}

/// `frank usage --lanes`: one row per group of the archive's `lane_runs` rows, as text or as JSON.
/// `window` is `[since, until)` in epoch milliseconds on `started_ms`, each bound optional. A run with
/// no start time is left out of a windowed view. Bake-off runs join no group: the text ends with how
/// many the window held, the JSON carries that count as `bakeoffRunsLeftOut`, and neither says it when
/// there were none.
pub fn lane_stats_text<T: Table>(
    path: &Path,
    keys: &[LaneKey],
    window: (Option<i64>, Option<i64>),
    json: bool,
    busy_timeout_ms: u64,
) -> anyhow::Result<String> {
    let conn = frank_archive::session_archive::open_read_only_at(
        path,
        u32::try_from(busy_timeout_ms).unwrap_or(u32::MAX),
    )?;
    let mut stmt = conn.prepare(LANE_ROWS_SQL)?;
    let rows = stmt.query_map((window.0, window.1, BAKE_LABEL_PATTERN), |row| {
        Ok(LaneRow {
            seat: row.get(0)?,
            playbook: row.get(1)?,
            model: row.get(2)?,
            total_tokens: row.get(3)?,
            cost_nano: row.get(4)?,
            wall_ms: row.get(5)?,
            cost_source: row.get(6)?,
            landed: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
            state: row.get(8)?,
            output_tokens: row.get(9)?,
            model_time_ms: row.get(10)?,
            bake_off: row.get(11)?,
            lane: row.get(12)?,
            profile: row.get(13)?,
        })
    })?;
    let mut groups: BTreeMap<Vec<Option<String>>, LaneGroup> = BTreeMap::new();
    let mut left_out: u64 = 0;
    for row in rows {
        let row = row?;
        if row.bake_off {
            left_out += 1;
            continue;
        }
        let key = keys.iter().map(|key| key.value(&row)).collect();
        groups.entry(key).or_default().add(&row);
    }
    if json {
        return lanes_json(keys, &groups, left_out);
    }
    let mut header: Vec<String> = keys.iter().map(|key| key.name().to_owned()).collect();
    header.extend(
        [
            "runs",
            "excluded",
            "landed",
            "settled",
            "success",
            "tokens mean",
            "tokens median",
            "tokens p90",
            "tokens total",
            "cost mean",
            "cost median",
            "cost p90",
            "cost total",
            "cost source",
            "cost/landed",
            "wall mean",
            "wall median",
            "wall p90",
            "wall total",
            "minutes p50",
            "minutes p95",
            "output tok/s",
        ]
        .map(str::to_owned),
    );
    let mut cells = vec![header];
    for (key, group) in &groups {
        cells.push(lane_cells(key, group));
    }
    let mut text = table_block::<T>(cells);
    if groups.is_empty() {
        let empty = if left_out > 0 {
            "No lane runs other than bake-off runs.\n"
        } else if window == (None, None) {
            "No lane runs: the archive holds no lane_runs rows.\n"
        } else {
            "No lane runs in the window.\n"
        };
        text.push_str(empty);
    } else {
        let runs: i64 = groups.values().map(|group| group.runs).sum();
        let excluded: i64 = groups.values().map(|group| group.excluded).sum();
        let unpriced: i64 = groups.values().map(|group| group.unpriced).sum();
        text.push_str(&format!(
            "total: {runs} run(s), {excluded} excluded (zero tokens), {unpriced} unpriced (cost unknown)\n"
        ));
    }
    if left_out > 0 {
        let noun = if left_out == 1 { "run" } else { "runs" };
        text.push_str(&format!("left out: {left_out} bake-off {noun}\n"));
    }
    Ok(text)
}

/// One table row of a lane group: its key cells, then the counts, then the statistics.
fn lane_cells(key: &[Option<String>], group: &LaneGroup) -> Vec<String> {
    let mut cells: Vec<String> = key
        .iter()
        .map(|value| dash(value.as_deref().unwrap_or("")))
        .collect();
    cells.push(group.runs.to_string());
    cells.push(group.excluded.to_string());
    cells.push(group.landed.to_string());
    cells.push(group.settled.to_string());
    cells.push(
        group
            .success_rate()
            .map_or_else(|| "-".to_owned(), |rate| format!("{:.1}%", rate * 100.0)),
    );
    cells.extend(stat_cells(
        stats(&group.tokens),
        |value| format!("{value:.1}"),
        |value| value.to_string(),
    ));
    cells.extend(stat_cells(
        stats(&group.cost),
        |value| Cost(value.round() as i64).to_string(),
        |value| Cost(value).to_string(),
    ));
    cells.push(group.cost_source().to_owned());
    cells.push(
        group
            .cost_per_landed()
            .map_or_else(|| "-".to_owned(), |nano| Cost(nano).to_string()),
    );
    cells.extend(stat_cells(
        stats(&group.wall),
        |value| format!("{:.1}", value / 1000.0),
        |value| format!("{:.1}", value as f64 / 1000.0),
    ));
    let minutes = group.minutes();
    cells.push(minutes.map_or_else(|| "-".to_owned(), |(p50, _)| format!("{p50:.1}")));
    cells.push(minutes.map_or_else(|| "-".to_owned(), |(_, p95)| format!("{p95:.1}")));
    cells.push(
        group
            .output_tps()
            .map_or_else(|| "-".to_owned(), |tps| format!("{tps:.1}")),
    );
    cells
}

/// The mean, median, p90 and total cells of one column: the first two through `fractional`, the last
/// two through `whole`. A column with no value prints `-` in all four.
fn stat_cells(
    stat: Option<Stats>,
    fractional: impl Fn(f64) -> String,
    whole: impl Fn(i64) -> String,
) -> [String; 4] {
    match stat {
        Some(stat) => [
            fractional(stat.mean),
            fractional(stat.median),
            whole(stat.p90),
            whole(stat.total),
        ],
        None => std::array::from_fn(|_| "-".to_owned()),
    }
}

fn lanes_json(
    keys: &[LaneKey],
    groups: &BTreeMap<Vec<Option<String>>, LaneGroup>,
    left_out: u64,
) -> anyhow::Result<String> {
    let lanes: Vec<serde_json::Value> =
        groups
            .iter()
            .map(|(key, group)| {
                let mut lane: serde_json::Map<String, serde_json::Value> = keys
                    .iter()
                    .zip(key)
                    .map(|(kind, value)| (kind.name().to_owned(), serde_json::json!(value)))
                    .collect();
                lane.extend([
                ("runs".to_owned(), serde_json::json!(group.runs)),
                ("spawns".to_owned(), serde_json::json!(group.runs)),
                ("excluded".to_owned(), serde_json::json!(group.excluded)),
                ("unpriced".to_owned(), serde_json::json!(group.unpriced)),
                ("landed".to_owned(), serde_json::json!(group.landed)),
                ("settled".to_owned(), serde_json::json!(group.settled)),
                (
                    "successRate".to_owned(),
                    serde_json::json!(group.success_rate()),
                ),
                ("tokens".to_owned(), token_json(stats(&group.tokens))),
                ("cost".to_owned(), cost_json(stats(&group.cost))),
                (
                    "costSource".to_owned(),
                    serde_json::json!(group.cost_source()),
                ),
                (
                    "costPerLanded".to_owned(),
                    group.cost_per_landed().map_or(serde_json::Value::Null, |nano| {
                        serde_json::json!({"nanoUsd": nano, "usd": Cost(nano).to_string()})
                    }),
                ),
                ("wallSeconds".to_owned(), wall_json(stats(&group.wall))),
                (
                    "minutes".to_owned(),
                    group.minutes().map_or(serde_json::Value::Null, |(p50, p95)| {
                        serde_json::json!({"p50": p50, "p95": p95})
                    }),
                ),
                ("outputTokensPerSecond".to_owned(), serde_json::json!(group.output_tps())),
            ]);
                serde_json::Value::Object(lane)
            })
            .collect();
    let mut body = serde_json::json!({"lanes": lanes});
    if left_out > 0 {
        body["bakeoffRunsLeftOut"] = serde_json::json!(left_out);
    }
    serde_json::to_string_pretty(&body)
        .context("encoding the lanes view")
        .map(|text| format!("{text}\n"))
}

fn token_json(stat: Option<Stats>) -> serde_json::Value {
    stat.map_or(serde_json::Value::Null, |stat| {
        serde_json::json!({
            "mean": stat.mean,
            "median": stat.median,
            "p90": stat.p90,
            "total": stat.total,
        })
    })
}

fn cost_json(stat: Option<Stats>) -> serde_json::Value {
    stat.map_or(serde_json::Value::Null, |stat| {
        serde_json::json!({
            "mean": stat.mean,
            "median": stat.median,
            "p90": stat.p90,
            "total": stat.total,
            "usd": Cost(stat.total).to_string(),
        })
    })
}

fn wall_json(stat: Option<Stats>) -> serde_json::Value {
    stat.map_or(serde_json::Value::Null, |stat| {
        serde_json::json!({
            "mean": stat.mean / 1000.0,
            "median": stat.median / 1000.0,
            "p90": stat.p90 as f64 / 1000.0,
            "total": stat.total as f64 / 1000.0,
        })
    })
}

const ISSUES_SQL: &str = "SELECT issue, COUNT(*), SUM(total_tokens), SUM(cost_nano), SUM(landed), SUM(CASE WHEN state='failed' THEN 1 ELSE 0 END), MIN(started_ms), MAX(started_ms) FROM lane_runs WHERE issue IS NOT NULL GROUP BY issue ORDER BY issue";

/// One issue number's lane runs, summed.
struct IssueRow {
    issue: i64,
    runs: i64,
    tokens: Option<i64>,
    cost_nano: Option<i64>,
    landed: Option<i64>,
    failed: i64,
    first_ms: Option<i64>,
    last_ms: Option<i64>,
}

/// `frank usage --issues`: one row per issue number the archive's `lane_runs` rows carry, as text or as JSON.
pub fn issues_text<T: Table>(
    path: &Path,
    json: bool,
    busy_timeout_ms: u64,
) -> anyhow::Result<String> {
    let conn = frank_archive::session_archive::open_read_only_at(
        path,
        u32::try_from(busy_timeout_ms).unwrap_or(u32::MAX),
    )?;
    let mut stmt = conn.prepare(ISSUES_SQL)?;
    let rows = stmt.query_map([], |row| {
        Ok(IssueRow {
            issue: row.get(0)?,
            runs: row.get(1)?,
            tokens: row.get(2)?,
            cost_nano: row.get(3)?,
            landed: row.get(4)?,
            failed: row.get(5)?,
            first_ms: row.get(6)?,
            last_ms: row.get(7)?,
        })
    })?;
    let mut issues = Vec::new();
    for row in rows {
        issues.push(row?);
    }
    let untagged: i64 = conn.query_row(
        "SELECT COUNT(*) FROM lane_runs WHERE issue IS NULL",
        [],
        |row| row.get(0),
    )?;
    if json {
        return issues_json(&issues);
    }
    let mut cells = vec![
        [
            "issue",
            "runs",
            "tokens",
            "cost",
            "landed",
            "failed",
            "first run",
            "last run",
        ]
        .map(str::to_owned)
        .to_vec(),
    ];
    for issue in &issues {
        cells.push(vec![
            format!("#{}", issue.issue),
            issue.runs.to_string(),
            issue
                .tokens
                .map_or_else(|| "-".to_owned(), |tokens| tokens.to_string()),
            issue
                .cost_nano
                .map_or_else(|| "-".to_owned(), |nano| Cost(nano).to_string()),
            issue
                .landed
                .map_or_else(|| "-".to_owned(), |landed| landed.to_string()),
            issue.failed.to_string(),
            utc_minute(issue.first_ms),
            utc_minute(issue.last_ms),
        ]);
    }
    let mut text = table_block::<T>(cells);
    if issues.is_empty() {
        text.push_str("No lane runs carry an issue number: run frank sessions archive.\n");
    } else {
        text.push_str(&format!(
            "total: {} issue(s), {untagged} run(s) with no issue number\n",
            issues.len()
        ));
    }
    Ok(text)
}

/// The UTC minute an epoch-millisecond instant falls in, as `YYYY-MM-DD HH:MM`; `-` when absent.
fn utc_minute(ms: Option<i64>) -> String {
    ms.and_then(DateTime::<Utc>::from_timestamp_millis)
        .map_or_else(
            || "-".to_owned(),
            |at| at.format("%Y-%m-%d %H:%M").to_string(),
        )
}

fn issues_json(issues: &[IssueRow]) -> anyhow::Result<String> {
    let rows: Vec<serde_json::Value> = issues
        .iter()
        .map(|issue| {
            serde_json::json!({
                "issue": issue.issue,
                "runs": issue.runs,
                "tokens": issue.tokens,
                "costUsd": issue.cost_nano.map(|nano| Cost(nano).to_string()),
                "landed": issue.landed,
                "failed": issue.failed,
                "firstRunMs": issue.first_ms,
                "lastRunMs": issue.last_ms,
            })
        })
        .collect();
    serde_json::to_string_pretty(&serde_json::json!({"issues": rows}))
        .context("encoding the issues view")
        .map(|text| format!("{text}\n"))
}
