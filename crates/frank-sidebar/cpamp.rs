use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::TimeZone;
use serde_json::Value;

const REFRESH_INTERVAL: Duration = Duration::from_secs(10);
const SQLITE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
pub struct CpampRequest {
    pub id: i64,
    pub ts_ms: i64,
    pub provider: String,
    pub model: String,
    pub account: String,
    pub status: u16,
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cached: u64,
    pub latency_ms: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub effort: Option<String>,
    pub tier: Option<String>,
}

impl CpampRequest {
    pub fn tok_per_s(&self) -> Option<f64> {
        let latency = self.latency_ms?;
        let ttft = self.ttft_ms?;
        let elapsed = latency.checked_sub(ttft)?;
        (elapsed > 0).then(|| self.output as f64 / (elapsed as f64 / 1000.0))
    }

    pub fn cost_usd(&self, prices: &CpampPrices) -> Option<f64> {
        let price = prices.0.get(&self.model)?;
        let cached = self.cached.min(self.input);
        let prompt = (self.input - cached) as f64;
        let cached_rate = if price.cache_read_per_1m == 0.0 {
            price.prompt_per_1m
        } else {
            price.cache_read_per_1m
        };
        Some(
            (prompt * price.prompt_per_1m
                + cached as f64 * cached_rate
                + self.output as f64 * price.completion_per_1m)
                / 1_000_000.0,
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CpampPrice {
    pub prompt_per_1m: f64,
    pub completion_per_1m: f64,
    pub cache_read_per_1m: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CpampPrices(pub HashMap<String, CpampPrice>);

#[derive(Debug, Clone, PartialEq)]
pub struct CpampQuotaWindow {
    pub account: String,
    pub provider: String,
    pub window: String,
    pub used_percent: f64,
    pub cycle_end_ms: Option<i64>,
    pub observed_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CpampDay {
    pub calls: u64,
    pub failed: u64,
    pub tokens: u64,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CpampSnapshot {
    pub fetched_ms: i64,
    pub requests: Vec<CpampRequest>,
    pub prices: CpampPrices,
    pub quota: Vec<CpampQuotaWindow>,
    pub today: CpampDay,
}

fn sqlite_query(db: &Path, sql: &str) -> Result<Value, String> {
    let mut child = Command::new("sqlite3")
        .arg("-readonly")
        .arg("-json")
        .arg(db)
        .arg(sql)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to start sqlite3: {e}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("missing sqlite3 stdout".to_owned());
    };
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let started = Instant::now();
    loop {
        let polled = match child.try_wait() {
            Ok(polled) => polled,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(format!("sqlite3 wait failed: {e}"));
            }
        };
        match polled {
            Some(status) => {
                let bytes = reader
                    .join()
                    .map_err(|_| "sqlite3 reader thread panicked".to_owned())?
                    .map_err(|e| format!("sqlite3 output failed: {e}"))?;
                if !status.success() {
                    return Err("sqlite3 query failed".to_owned());
                }
                if bytes.is_empty() {
                    return Ok(Value::Array(Vec::new()));
                }
                return serde_json::from_slice(&bytes)
                    .map_err(|e| format!("sqlite3 JSON parse failed: {e}"));
            }
            None if started.elapsed() >= SQLITE_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err("sqlite3 query timed out after 3 seconds".to_owned());
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn rows(value: Value) -> Result<Vec<Value>, String> {
    value
        .as_array()
        .cloned()
        .ok_or_else(|| "sqlite3 JSON result was not an array".to_owned())
}
fn str_at(row: &Value, key: &str) -> String {
    row.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}
fn i64_at(row: &Value, key: &str) -> i64 {
    row.get(key).and_then(Value::as_i64).unwrap_or(0)
}
fn u64_at(row: &Value, key: &str) -> u64 {
    row.get(key).and_then(Value::as_u64).unwrap_or(0)
}
fn optional_u64(row: &Value, key: &str) -> Option<u64> {
    row.get(key).and_then(Value::as_u64)
}
fn optional_string(row: &Value, key: &str) -> Option<String> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn read_snapshot(
    db: &Path,
    now_ms: i64,
    local_midnight_ms: i64,
) -> Result<CpampSnapshot, String> {
    if !db.is_file() {
        return Err(format!("CPA Manager database not found: {}", db.display()));
    }
    let request_sql = "select id,timestamp_ms,provider,model,coalesce(nullif(auth_label_snapshot,''),account_snapshot,'') as account,failed,fail_status_code,input_tokens,output_tokens,reasoning_tokens,cached_tokens,latency_ms,ttft_ms,reasoning_effort,service_tier,requested_model,resolved_model from usage_events order by timestamp_ms desc limit 200";
    let request_rows = rows(sqlite_query(db, request_sql)?)?;
    let requests: Vec<CpampRequest> = request_rows
        .iter()
        .map(|row| {
            let failed = i64_at(row, "failed") != 0;
            let resolved = str_at(row, "resolved_model");
            CpampRequest {
                id: i64_at(row, "id"),
                ts_ms: i64_at(row, "timestamp_ms"),
                provider: str_at(row, "provider"),
                model: if resolved.is_empty() {
                    str_at(row, "model")
                } else {
                    resolved
                },
                account: str_at(row, "account"),
                status: if failed {
                    row.get("fail_status_code")
                        .and_then(Value::as_u64)
                        .unwrap_or(500)
                        .min(u16::MAX as u64) as u16
                } else {
                    200
                },
                input: u64_at(row, "input_tokens"),
                output: u64_at(row, "output_tokens"),
                reasoning: u64_at(row, "reasoning_tokens"),
                cached: u64_at(row, "cached_tokens"),
                latency_ms: optional_u64(row, "latency_ms"),
                ttft_ms: optional_u64(row, "ttft_ms"),
                effort: optional_string(row, "reasoning_effort"),
                tier: optional_string(row, "service_tier"),
            }
        })
        .collect();

    let mut prices = CpampPrices::default();
    if let Ok(price_rows) = sqlite_query(
        db,
        "select model,prompt_per_1m,completion_per_1m,cache_read_per_1m,prompt_configured,completion_configured,cache_read_configured from model_prices where prompt_configured=1 and completion_configured=1",
    )
    .and_then(rows)
    {
        for row in price_rows {
            prices.0.insert(
                str_at(&row, "model"),
                CpampPrice {
                    prompt_per_1m: row
                        .get("prompt_per_1m")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    completion_per_1m: row
                        .get("completion_per_1m")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    cache_read_per_1m: row
                        .get("cache_read_per_1m")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                },
            );
        }
    }

    let quota_sql = "select w.account_key,w.provider,w.provider_window_id,(select s.observed_at_ms||'|'||ifnull(s.cycle_end_ms,'')||'|'||ifnull(s.used_percent,'') from account_quota_snapshots s where s.account_key=w.account_key and s.provider=w.provider and s.provider_window_id=w.provider_window_id and s.model_scope_kind=w.model_scope_kind and s.model_scope_key is w.model_scope_key order by s.observed_at_ms desc limit 1) v from account_quota_windows w where w.availability IN ('active','exhausted')";
    let quota = rows(sqlite_query(db, quota_sql).unwrap_or(Value::Array(Vec::new())))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            let packed = str_at(&row, "v");
            let mut fields = packed.split('|');
            let observed_at_ms = fields.next()?.parse().ok()?;
            let cycle_end_ms = fields
                .next()
                .filter(|value| !value.is_empty())
                .and_then(|value| value.parse().ok());
            let used_percent = fields.next()?.parse().ok()?;
            let account_key = str_at(&row, "account_key");
            let provider = str_at(&row, "provider");
            Some(CpampQuotaWindow {
                account: quota_account_label(&account_key, &provider),
                provider,
                window: str_at(&row, "provider_window_id"),
                used_percent,
                cycle_end_ms,
                observed_at_ms,
            })
        })
        .collect();

    fn quota_account_label(key: &str, provider: &str) -> String {
        let parts = key.split(':').collect::<Vec<_>>();
        if parts.len() <= 4 || parts.get(2) != Some(&"file-index") {
            return key.to_owned();
        }
        let hex = parts[4];
        if hex.len() % 2 != 0 {
            return key.to_owned();
        }
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16))
            .collect::<Result<Vec<_>, _>>();
        let Ok(bytes) = bytes else {
            return key.to_owned();
        };
        let Ok(label) = String::from_utf8(bytes) else {
            return key.to_owned();
        };
        let label = label
            .strip_prefix(&format!("{provider}-"))
            .unwrap_or(&label);
        label.strip_suffix(".json").unwrap_or(label).to_owned()
    }
    let today_sql = format!(
        "select count(*) calls,coalesce(sum(failed),0) failed,coalesce(sum(total_tokens),0) tokens from usage_events where timestamp_ms >= {local_midnight_ms}"
    );
    let today_row = rows(sqlite_query(db, &today_sql).unwrap_or(Value::Array(Vec::new())))
        .ok()
        .and_then(|mut rows| {
            if rows.is_empty() {
                None
            } else {
                Some(rows.remove(0))
            }
        })
        .unwrap_or(Value::Null);
    let mut today = CpampDay {
        calls: u64_at(&today_row, "calls"),
        failed: u64_at(&today_row, "failed"),
        tokens: u64_at(&today_row, "tokens"),
        cost_usd: None,
    };
    if !prices.0.is_empty() {
        let models = prices
            .0
            .keys()
            .map(|model| format!("'{}'", model.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        let cost_sql = format!(
            "select model,sum(input_tokens) input_tokens,sum(output_tokens) output_tokens,sum(cached_tokens) cached_tokens from usage_events where timestamp_ms >= {local_midnight_ms} and model in ({models}) group by model"
        );
        if let Ok(cost_rows) = sqlite_query(db, &cost_sql).and_then(rows) {
            let mut total_cost = 0.0;
            let mut has_rate = false;
            for row in cost_rows {
                if let Some(price) = prices.0.get(&str_at(&row, "model")) {
                    let input = u64_at(&row, "input_tokens");
                    let cached = u64_at(&row, "cached_tokens").min(input);
                    let cache_rate = if price.cache_read_per_1m == 0.0 {
                        price.prompt_per_1m
                    } else {
                        price.cache_read_per_1m
                    };
                    total_cost += ((input - cached) as f64 * price.prompt_per_1m
                        + cached as f64 * cache_rate
                        + u64_at(&row, "output_tokens") as f64 * price.completion_per_1m)
                        / 1_000_000.0;
                    has_rate = true;
                }
            }
            today.cost_usd = has_rate.then_some(total_cost);
        }
    }
    Ok(CpampSnapshot {
        fetched_ms: now_ms,
        requests,
        prices,
        quota,
        today,
    })
}

pub fn default_db_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("FRANK_CPAMP_DB") {
        return Some(PathBuf::from(path));
    }
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let root = home.join("cpa-manager-plus");
    let mut candidates = std::fs::read_dir(root)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("data/usage.sqlite"))
        .filter(|path| path.is_file())
        .filter_map(|path| {
            let modified = path.metadata().ok()?.modified().ok()?;
            Some((path, modified))
        })
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(_, modified)| *modified);
    candidates.pop().map(|(path, _)| path)
}

struct SharedState {
    last_attempt: Option<Instant>,
    refreshing: bool,
    snapshot: Option<Arc<CpampSnapshot>>,
}
static SHARED: OnceLock<Arc<Mutex<SharedState>>> = OnceLock::new();
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Data-equality for a refresh. `fetched_ms` is stamped on every read, so it is excluded.
fn same_data(left: &CpampSnapshot, right: &CpampSnapshot) -> bool {
    left.requests == right.requests && left.prices == right.prices && left.quota == right.quota && left.today == right.today
}

/// Count of refreshes that changed the cpamp snapshot. The tick compares this to repaint only on change.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub fn shared() -> Option<Arc<CpampSnapshot>> {
    let state = SHARED.get_or_init(|| {
        Arc::new(Mutex::new(SharedState {
            last_attempt: None,
            refreshing: false,
            snapshot: None,
        }))
    });
    let mut state = state.lock().ok()?;
    let due = state
        .last_attempt
        .map(|at| at.elapsed() >= REFRESH_INTERVAL)
        .unwrap_or(true);
    if due && !state.refreshing {
        state.last_attempt = Some(Instant::now());
        if let Some(path) = default_db_path() {
            state.refreshing = true;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_millis() as i64;
            let midnight = chrono::Local::now()
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .and_then(|value| chrono::Local.from_local_datetime(&value).single())
                .and_then(|value| value.timestamp_nanos_opt())
                .map(|value| value / 1_000_000)
                .unwrap_or(now);
            let shared = Arc::clone(SHARED.get().unwrap());
            thread::spawn(move || {
                let snapshot = read_snapshot(&path, now, midnight).ok();
                if let Ok(mut state) = shared.lock() {
                    if let Some(snapshot) = snapshot {
                        let changed = !state.snapshot.as_deref().is_some_and(|current| same_data(current, &snapshot));
                        state.snapshot = Some(Arc::new(snapshot));
                        if changed {
                            GENERATION.fetch_add(1, Ordering::Release);
                        }
                    }
                    state.refreshing = false;
                }
            });
        }
    }
    state.snapshot.clone()
}

