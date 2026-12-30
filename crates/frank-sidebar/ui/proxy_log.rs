use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

use serde_json::Value;

/// The CLI proxy log directory for the current home directory.
pub fn log_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".cli-proxy-api/logs")
}

/// Proxy request-body directory prefix and body file naming.
const REQUEST_BODY_PREFIX: &str = "request-log-parts-request-body-";

fn is_body_file(name: &str) -> bool {
    name.starts_with("body-") && name.ends_with(".tmp")
}

#[derive(Debug, Clone, PartialEq)]
pub struct TailRow {
    pub time: String,
    pub status: u16,
    pub success: bool,
    pub latency_secs: f64,
    pub method: String,
    pub path: String,
    /// Request ID emitted by gin's logger; joined to selector rows.
    pub request_id: Option<String>,
    /// Provider and masked account derived from the selector auth token.
    pub provider: String,
    pub account: String,
    /// Present only when explicitly recorded in the request log.
    pub model: Option<String>,
}

/// A bounded snapshot refreshed away from the rendering thread.
static LIVE_REQUESTS: OnceLock<Arc<Mutex<Vec<TailRow>>>> = OnceLock::new();

fn refresh_if_visible<T>(visible: bool, load: impl FnOnce() -> T) -> Option<T> {
    visible.then(load)
}
/// Return the most recently parsed request rows without reading the log on the caller.
pub fn live_requests() -> Vec<TailRow> {
    let cache = LIVE_REQUESTS.get_or_init(|| {
        let rows = Arc::new(Mutex::new(Vec::new()));
        let worker_rows = Arc::clone(&rows);
        thread::spawn(move || loop {
            crate::ui::tab_gate::wait_any_visible(&["Usage", "Proxy"]);
            let Some(snapshot) = refresh_if_visible(
                crate::ui::tab_gate::is_visible("Usage") || crate::ui::tab_gate::is_visible("Proxy"),
                || tail_main_log(200),
            ) else {
                continue;
            };
            if let Ok(mut cached) = worker_rows.lock() {
                *cached = snapshot;
            }
            thread::sleep(Duration::from_secs(3));
        });
        rows
    });
    cache.lock().map(|rows| rows.clone()).unwrap_or_default()
}

/// Parse the last `n` valid request lines in main.log, with the newest row last.
pub fn tail_main_log(n: usize) -> Vec<TailRow> {
    if n == 0 {
        return Vec::new();
    }
    let path = log_dir().join("main.log");
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(length) = file.metadata().map(|metadata| metadata.len()) else {
        return Vec::new();
    };
    let start = length.saturating_sub(1024 * 1024);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.by_ref().take(1024 * 1024).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let first_line = if start == 0 {
        0
    } else {
        bytes.iter().position(|byte| *byte == b'\n').map_or(bytes.len(), |index| index + 1)
    };
    let text = String::from_utf8_lossy(&bytes[first_line..]);
    parse_main_rows(&text)
        .into_iter()
        .rev()
        .take(n)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn selector_routes<'a>(lines: impl Iterator<Item = &'a str>) -> std::collections::HashMap<String, String> {
    lines.filter_map(|line| {
        if !line.contains("[selector.go:") { return None; }
        let request_id = line.split_once("] ")?.1.strip_prefix('[')?.split_once(']')?.0;
        let auth = line.split_once(" auth=")?.1.split_whitespace().next()?;
        Some((request_id.to_owned(), auth.to_owned()))
    }).collect()
}
fn parse_main_rows(text: &str) -> Vec<TailRow> {
    let routes = selector_routes(text.lines());
    text.lines().filter_map(parse_main_line).map(|mut row| {
        if let Some(auth) = row.request_id.as_deref().and_then(|id| routes.get(id)) {
            let (provider, account) = route_from_auth(auth);
            row.provider = provider;
            row.account = crate::account_mask::mask_account_email(&account).into_owned();
        }
        row
    }).collect()
}

pub(crate) fn route_from_auth(auth: &str) -> (String, String) {
    if let Some(name) = auth.strip_prefix("openai-compatibility:").and_then(|rest| rest.split(':').next()) {
        return (name.to_owned(), "-".to_owned());
    }
    if let Some(rest) = auth.strip_prefix("codex-")
        && let Some((_, email)) = rest.split_once('-') {
            let email = email.strip_suffix("-pro.json").unwrap_or(email);
            if email.contains('@') { return ("codex".to_owned(), email.to_owned()); }
        }
    auth.split_once('-').filter(|(provider, _)| !provider.is_empty())
        .map(|(provider, _)| (provider.to_owned(), "-".to_owned()))
        .unwrap_or_else(|| ("-".to_owned(), "-".to_owned()))
}

pub(crate) fn parse_main_line(line: &str) -> Option<TailRow> {
    let time = line.strip_prefix('[')?.split_once(']')?.0.to_string();
    let (_, remainder) = line.split_once("[gin_logger.go:")?;
    let (_, record) = remainder.split_once("] ")?;
    let mut fields = record.split('|').map(str::trim);
    let status = fields.next()?.parse().ok()?;
    let latency_secs = parse_duration(fields.next()?)?;
    let request = fields.nth(1)?;
    let (method, path) = request.split_once(' ')?;
    let path = path.trim().trim_matches('"');
    if method.is_empty() || path.is_empty() {
        return None;
    }
    // Some log formats append a `model=<name>` annotation; never infer it from a route.
    let model = record
        .split_whitespace()
        .find_map(|token| token.strip_prefix("model="))
        .map(|value| value.trim_matches('"'))
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let request_prefix = line.split_once("[gin_logger.go:")?.0;
    let (_, after_timestamp) = request_prefix.split_once("] ")?;
    let request_id = after_timestamp
        .strip_prefix('[')?
        .split_once(']')?.0;
    let request_id = (request_id != "--------" && !request_id.is_empty())
        .then(|| request_id.to_owned());
    Some(TailRow {
        time,
        status,
        success: (200..300).contains(&status),
        latency_secs,
        method: method.to_string(),
        path: path.to_string(),
        request_id,
        provider: "-".to_owned(),
        account: "-".to_owned(),
        model,
    })
}

fn parse_duration(value: &str) -> Option<f64> {
    let (number, multiplier) = if let Some(number) = value.strip_suffix("ms") {
        (number.trim(), 0.001)
    } else if let Some(number) = value.strip_suffix("µs").or_else(|| value.strip_suffix("us")) {
        (number.trim(), 0.000001)
    } else {
        let number = value.strip_suffix('s')?;
        (number.trim(), 1.0)
    };
    let seconds = number.parse::<f64>().ok()? * multiplier;
    seconds.is_finite().then_some(seconds)
}

#[derive(Debug, Clone)]
pub struct BodyInfo {
    pub model: String,
    pub mtime: SystemTime,
}

/// Read recent proxy request bodies, newest first; only the top-level model is retained.
pub fn recent_bodies(n: usize) -> Vec<BodyInfo> {
    if n == 0 {
        return Vec::new();
    }
    let root = log_dir();
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut bodies = Vec::new();
    for entry in entries.flatten() {
        let directory = entry.path();
        let Some(name) = directory.file_name().and_then(|name| name.to_str()) else { continue };
        if !name.starts_with(REQUEST_BODY_PREFIX) {
            continue;
        }
        let Ok(files) = fs::read_dir(directory) else { continue };
        for file in files.flatten() {
            let path = file.path();
            if !path.file_name().and_then(|name| name.to_str()).is_some_and(is_body_file) {
                continue;
            }
            let Ok(metadata) = file.metadata() else { continue };
            let Ok(mtime) = metadata.modified() else { continue };
            let Ok(text) = fs::read_to_string(&path) else { continue };
            let Ok(value) = serde_json::from_str::<Value>(&text) else { continue };
            let Some(model) = value.get("model").and_then(Value::as_str) else { continue };
            bodies.push(BodyInfo { model: model.to_string(), mtime });
        }
    }
    bodies.sort_by_key(|b| std::cmp::Reverse(b.mtime));
    bodies.truncate(n.min(50));
    bodies
}

