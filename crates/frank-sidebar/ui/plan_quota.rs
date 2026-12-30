use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use crate::account_mask::mask_account_email;

/// One plan limit row the Usage tab draws. `window` names the window, `resets_at` and `runs_out` are
/// the host's own text, and `api_usd` is the API-equivalent estimate when the host publishes one.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanLimit {
    pub provider: String,
    pub account: String,
    pub window: String,
    pub used: Option<f64>,
    pub resets_at: Option<String>,
    pub runs_out: Option<String>,
    pub runs_out_ms: Option<i64>,
    pub api_usd: Option<f64>,
}

/// The shown name of each account the host last published, keyed by its label. An account absent here
/// draws its label as before. Only the drawn text changes; every key and value the panel matches on stays the label.
static ACCOUNT_NAMES: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// Replaces the shown account names. A later publish replaces them.
pub fn publish_account_names(names: BTreeMap<String, String>) {
    *ACCOUNT_NAMES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = names;
}

/// A copy of the shown account names the host last published, keyed by label.
pub fn account_names() -> BTreeMap<String, String> {
    ACCOUNT_NAMES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

/// The shown name the host published for the account `label`, `None` when it published none.
pub fn account_name(label: &str) -> Option<String> {
    ACCOUNT_NAMES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(label)
        .cloned()
}

/// The text an account draws as: its shown name, else its label with the local part of an email masked.
pub fn drawn_account(account: &str) -> String {
    account_name(account).unwrap_or_else(|| mask_account_email(account).into_owned())
}

/// The text a flat by-account list draws for the raw account `raw`, where `keys` are the raw accounts of
/// that list: its shown name, followed by the raw label in brackets when that name is another raw account
/// of the list (`user (chatgpt)`). `None` when the host published no name for `raw`.
pub fn flat_account_name(raw: &str, keys: &BTreeSet<&str>) -> Option<String> {
    let name = account_name(raw)?;
    Some(if name != raw && keys.contains(name.as_str()) {
        format!("{name} ({raw})")
    } else {
        name
    })
}

/// The limits the host last published. A later publish replaces them.
static PUBLISHED: Mutex<Option<Vec<PlanLimit>>> = Mutex::new(None);

/// Replaces the list the Usage tab draws. An empty list is a real reading: no limits to show.
pub fn publish_limits(limits: Vec<PlanLimit>) {
    *PUBLISHED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(limits);
}

/// One stored balance the Usage tab draws under the plan limits: the provider and accounts that
/// read one balance under one catalog base URL, its newest reading, and the global `lowBalanceUsd`
/// it is under.
#[derive(Clone, Debug, PartialEq)]
pub struct BalanceLine {
    pub provider: String,
    pub accounts: Vec<String>,
    pub remaining: f64,
    pub unit: String,
    pub observed_at_ms: i64,
    /// The threshold, set only when the reading is a dollar balance under it.
    pub low_under: Option<f64>,
}

/// The balance lines the host last published. A later publish replaces them.
static BALANCES: Mutex<Vec<BalanceLine>> = Mutex::new(Vec::new());

/// Replaces the balance lines the Usage tab draws. An empty list draws none.
pub fn publish_balances(lines: Vec<BalanceLine>) {
    *BALANCES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = lines;
}

pub fn current_balances() -> Vec<BalanceLine> {
    BALANCES.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

/// One running capped lane or capped lead tree's budget forecast row for the Usage tab.
#[derive(Clone, Debug, PartialEq)]
pub struct ForecastLine {
    pub kind: String,
    pub id: String,
    pub spent_usd: f64,
    pub cap_usd: f64,
    pub rate_usd_per_hour: f64,
    pub runs_out: Option<String>,
}

/// The forecast rows the host last published. `None` until the daemon answers; a later publish replaces them.
static FORECAST: Mutex<Option<Vec<ForecastLine>>> = Mutex::new(None);

/// Replaces the forecast rows the Usage tab draws. `None` or an empty list draws none.
pub fn set_forecast_rows(rows: Option<Vec<ForecastLine>>) {
    *FORECAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = rows;
}

pub fn current_forecast_rows() -> Vec<ForecastLine> {
    FORECAST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_default()
}

pub fn current_source() -> PlanLimitSource {
    if let Some(limits) = PUBLISHED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref() {
        return PlanLimitSource::Fixed(limits.clone());
    }
    PlanLimitSource::None
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlanLimitSource {
    Fixed(Vec<PlanLimit>),
    None,
}

/// Return limits in stable provider/account/window order for deterministic UI rendering.
pub fn ordered_plan_limits(mut limits: Vec<PlanLimit>) -> Vec<PlanLimit> {
    limits.sort_by(|a, b| {
        provider_order(&a.provider, &b.provider)
            .then_with(|| (&a.account, &a.window).cmp(&(&b.account, &b.window)))
    });
    limits
}

/// Provider rank: claude, then codex, then every other provider (tied, so the caller's provider/account/window tuple sorts them alphabetically).
fn provider_rank(provider: &str) -> u8 {
    match provider {
        "claude" => 0,
        "codex" => 1,
        _ => 2,
    }
}

/// Provider order for ACCOUNTS groups: claude, codex, then every other provider alphabetically.
pub(crate) fn provider_order(a: &str, b: &str) -> std::cmp::Ordering {
    provider_rank(a).cmp(&provider_rank(b)).then_with(|| a.cmp(b))
}

pub fn unavailable_line(reason: &str) -> String {
    format!("unavailable · {reason}")
}

