//! Subscription plans: a monthly fee per plan in `<agent_dir>/plans.toml`, and the share of that
//! fee a period covers.
//!
//! Source: earlier Frank `crates/frank_usage/src/lib.rs` (`Plan`, `upsert_plan`) and
//! `crates/frank_usage/src/query.rs` (`sub_cost_sql`, the fee-by-window split). The donor stores
//! plans in SQLite and divides by 30.4375 days; this store uses TOML and divides by the period
//! length, so a window covering half of a period gets exactly half of the fee.

use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use chrono::NaiveDate;
use frank_runtime::runtime::setup::Setup;
use frank_types::Cost;
use toml::{Table, Value};

pub const FILE_NAME: &str = "plans.toml";

const SCHEMA: &str = "\
# Subscription plans. One `[[plan]]` table per plan.
#   label:            unique name of the plan
#   monthly_fee_nano: monthly fee in nano-USD (1 USD = 1_000_000_000)
#   starts:           first day the plan applies, YYYY-MM-DD, inclusive
#   ends:             optional last day the plan applies, YYYY-MM-DD, inclusive
#   model:            optional model the plan covers
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub label: String,
    pub monthly_fee_nano: i64,
    pub starts: String,
    pub ends: Option<String>,
    pub model: Option<String>,
}

fn day(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()
}

/// The days of `[from, to)` that `plan` covers, and the length of `[from, to)`, both in days.
/// `None` when a date does not parse.
fn overlap(plan: &Plan, from: &str, to: &str) -> Option<(i64, i64)> {
    let from = day(from)?;
    let to = day(to)?;
    let starts = day(&plan.starts)?;
    let ends = match &plan.ends {
        Some(ends) => Some(day(ends)?.succ_opt()?),
        None => None,
    };
    let period = (to - from).num_days();
    if period <= 0 {
        return Some((0, period));
    }
    let lo = from.max(starts);
    let hi = ends.map_or(to, |ends| to.min(ends));
    Some(((hi - lo).num_days().max(0), period))
}

/// The part of `plan`'s monthly fee, in nano-USD, that falls on `[period_start, period_end)`.
/// The fee covers the whole period, so a window of half the period gets half the fee. Returns
/// 0 when a date does not parse or the plan does not overlap the period.
pub fn prorate(plan: &Plan, period_start: &str, period_end: &str) -> i64 {
    match overlap(plan, period_start, period_end) {
        Some((covered, period)) if covered > 0 && period > 0 => {
            (i128::from(plan.monthly_fee_nano) * i128::from(covered) / i128::from(period)) as i64
        }
        _ => 0,
    }
}

/// The cost of `[from, to)` in nano-USD: the sum of each plan's prorated fee. When no plan
/// overlaps the window, `session_usage_nano` is returned instead; `None` when neither is known.
pub fn plan_cost(
    plans: &[Plan],
    session_usage_nano: Option<i64>,
    from: &str,
    to: &str,
) -> Option<i64> {
    let covered = plans
        .iter()
        .any(|plan| matches!(overlap(plan, from, to), Some((days, _)) if days > 0));
    if !covered {
        return session_usage_nano;
    }
    Some(plans.iter().map(|plan| prorate(plan, from, to)).sum())
}

/// The label of the plan that applies on `today`: the first in file order whose `starts` to `ends`
/// (`ends` open when absent) covers the day and that names no model. `None` when no plan does, or
/// the file cannot be read.
pub fn current_plan(agent_dir: &Path, today: NaiveDate) -> Option<String> {
    list(agent_dir).ok()?.into_iter().find_map(|plan| {
        let covers = plan.model.is_none()
            && day(&plan.starts).is_some_and(|starts| starts <= today)
            && plan
                .ends
                .as_deref()
                .is_none_or(|ends| day(ends).is_some_and(|ends| today <= ends));
        covers.then_some(plan.label)
    })
}

/// Adds `plan` to `<agent_dir>/plans.toml`, creating the directory and file when missing.
/// Refuses an empty label, a negative fee, dates that are not `YYYY-MM-DD`, an end before the
/// start, and a label already in use.
pub fn add(agent_dir: &Path, plan: Plan) -> Result<()> {
    if plan.label.trim().is_empty() {
        bail!("plan label must not be empty");
    }
    if plan.monthly_fee_nano < 0 {
        bail!("plan fee must not be negative");
    }
    let starts = day(&plan.starts)
        .with_context(|| format!("plan start {:?} is not YYYY-MM-DD", plan.starts))?;
    if let Some(ends) = &plan.ends {
        let ends = day(ends).with_context(|| format!("plan end {ends:?} is not YYYY-MM-DD"))?;
        if ends < starts {
            bail!("plan ends before it starts");
        }
    }
    let mut plans = list(agent_dir)?;
    if plans.iter().any(|existing| existing.label == plan.label) {
        bail!("a plan labelled {:?} already exists", plan.label);
    }
    plans.push(plan);
    let path = agent_dir.join(FILE_NAME);
    frank_fs::durable_write::durable_write(&path, render(&plans)?.as_bytes())
}

/// The plans in `<agent_dir>/plans.toml` in file order; empty when the file is missing.
pub fn list(agent_dir: &Path) -> Result<Vec<Plan>> {
    let path = agent_dir.join(FILE_NAME);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let table: Table =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let Some(entries) = table.get("plan") else {
        return Ok(Vec::new());
    };
    let Some(entries) = entries.as_array() else {
        bail!("{}: `plan` must be an array of tables", path.display());
    };
    entries
        .iter()
        .map(|entry| plan_from(entry, &path))
        .collect()
}

fn plan_from(entry: &Value, path: &Path) -> Result<Plan> {
    let table = entry
        .as_table()
        .with_context(|| format!("{}: a plan is not a table", path.display()))?;
    let text = |key: &str| table.get(key).and_then(Value::as_str).map(str::to_owned);
    Ok(Plan {
        label: text("label").with_context(|| format!("{}: a plan has no label", path.display()))?,
        monthly_fee_nano: table
            .get("monthly_fee_nano")
            .and_then(Value::as_integer)
            .with_context(|| format!("{}: a plan has no monthly_fee_nano", path.display()))?,
        starts: text("starts")
            .with_context(|| format!("{}: a plan has no starts", path.display()))?,
        ends: text("ends"),
        model: text("model"),
    })
}

/// What `frank usage plan` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Store a plan and print its row. `fee` is a USD number.
    Add {
        label: String,
        fee: String,
        starts: String,
        ends: Option<String>,
        model: Option<String>,
    },
    /// Print one row per stored plan.
    List,
}

/// Runs one `frank usage plan` command against `<agent_dir>/plans.toml` and returns the rows to
/// print, each line ending in a newline.
pub fn run(change: &Change, trust_override: Option<bool>) -> Result<String> {
    let setup = Setup::load(trust_override)?;
    match change {
        Change::Add {
            label,
            fee,
            starts,
            ends,
            model,
        } => {
            let plan = Plan {
                label: label.trim().to_owned(),
                monthly_fee_nano: usd_nano(fee)?,
                starts: starts.trim().to_owned(),
                ends: ends.as_deref().map(str::to_owned),
                model: model.as_deref().map(str::to_owned),
            };
            add(&setup.agent_dir, plan.clone())?;
            Ok(format!("{}\n", plan_row(&plan)))
        }
        Change::List => {
            let plans = list(&setup.agent_dir)?;
            if plans.is_empty() {
                let path = setup.agent_dir.join(FILE_NAME);
                return Ok(format!("no plans in {}\n", path.display()));
            }
            Ok(plans
                .iter()
                .map(|plan| format!("{}\n", plan_row(plan)))
                .collect())
        }
    }
}

/// One plan as the command prints it: its label, its fee in USD, the days it covers, and the model
/// it covers when it names one.
fn plan_row(plan: &Plan) -> String {
    format!(
        "{} {} {}..{} {}",
        plan.label,
        Cost(plan.monthly_fee_nano),
        plan.starts,
        plan.ends.as_deref().unwrap_or("open"),
        plan.model.as_deref().unwrap_or("every model"),
    )
}

/// The nano-USD a `--fee` text names, read as the USD number `Cost` serializes to.
fn usd_nano(text: &str) -> Result<i64> {
    let text = text.trim();
    let cost: Cost = serde_json::from_str(text)
        .with_context(|| format!("plan fee {text:?} is not a USD amount"))?;
    Ok(cost.0)
}

fn render(plans: &[Plan]) -> Result<String> {
    let entries = plans
        .iter()
        .map(|plan| {
            let mut entry = Table::new();
            entry.insert("label".into(), Value::String(plan.label.clone()));
            entry.insert(
                "monthly_fee_nano".into(),
                Value::Integer(plan.monthly_fee_nano),
            );
            entry.insert("starts".into(), Value::String(plan.starts.clone()));
            if let Some(ends) = &plan.ends {
                entry.insert("ends".into(), Value::String(ends.clone()));
            }
            if let Some(model) = &plan.model {
                entry.insert("model".into(), Value::String(model.clone()));
            }
            Value::Table(entry)
        })
        .collect();
    let mut table = Table::new();
    table.insert("plan".into(), Value::Array(entries));
    Ok(format!("{SCHEMA}{}", toml::to_string(&table)?))
}
