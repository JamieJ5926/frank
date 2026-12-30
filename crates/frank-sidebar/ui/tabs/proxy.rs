use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use crate::ui::{
    kit,
    proxy_log::{live_requests, recent_bodies, BodyInfo, TailRow},
};
use crate::panel_data::usage_db::{self, UsageRow};

/// One Proxy tab row: a snapshot of one request from the proxy tail. Only the
/// fields the tab reads are kept; token counts stay `Option`, unknown is `None`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProxyRow {
    pub model: String,
    /// Request wall-clock time as the lead fills it at `panel_snapshot` time.
    pub time: String,
    /// HTTP method as the lead fills it at `panel_snapshot` time.
    pub method: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub attempt: u32,
    pub status: Option<u16>,
    pub latency_ms: Option<u64>,
    pub path: String,
    pub provider: String,
    pub account: String,
}

thread_local! {
    static SELECTED: Cell<usize> = const { Cell::new(0) };
    static PAUSED: Cell<bool> = const { Cell::new(false) };
    static SHOW_MANAGEMENT: Cell<bool> = const { Cell::new(false) };
    /// Rows captured the moment pause was engaged; the tail renders this
    /// snapshot instead of blanking while the producer keeps refreshing.
    static FROZEN: RefCell<Option<Vec<ProxyRow>>> = const { RefCell::new(None) };
}

struct ProxyUsage {
    stats: Vec<ProviderStat>,
    usage_error: Option<String>,
}

struct ProxyCache {
    usage: Mutex<Option<Arc<ProxyUsage>>>,
    bodies: Mutex<Vec<BodyInfo>>,
}

impl ProxyCache {
    fn start() -> Arc<Self> {
        static CACHE: OnceLock<Arc<ProxyCache>> = OnceLock::new();
        CACHE.get_or_init(|| {
            let cache = Arc::new(Self { usage: Mutex::new(None), bodies: Mutex::new(Vec::new()) });
            let worker = Arc::clone(&cache);
            thread::spawn(move || loop {
                if !crate::ui::tab_gate::is_visible("Proxy") {
                    crate::ui::tab_gate::wait_visible("Proxy");
                }
                worker.refresh();
                thread::sleep(Duration::from_secs(3));
            });
            cache
        }).clone()
    }

    fn refresh(&self) {
        let usage_db = usage_db::start(None);
        let usage = usage_db::snapshot(&usage_db);
        let stats = provider_stats(&usage.dump.requests);
        let bodies = recent_bodies(5);
        if let Ok(mut slot) = self.usage.lock() {
            *slot = Some(Arc::new(ProxyUsage { stats, usage_error: usage.error.clone() }));
        }
        if let Ok(mut slot) = self.bodies.lock() {
            *slot = bodies;
        }
    }

    fn usage_snapshot(&self) -> Option<Arc<ProxyUsage>> {
        self.usage.lock().ok()?.clone()
    }

    fn bodies_snapshot(&self) -> Vec<BodyInfo> {
        self.bodies.lock().map(|bodies| bodies.clone()).unwrap_or_default()
    }
}

/// Start the proxy cache worker, which refreshes only while Proxy is visible.
pub fn warm() {
    let _ = ProxyCache::start();
}

/// Rows the tail shows: the frozen snapshot while paused, else the live feed.
fn tail_rows() -> Vec<ProxyRow> {
    if PAUSED.with(Cell::get) {
        return FROZEN.with(|frozen| frozen.borrow().clone()).unwrap_or_default();
    }
    typed_rows()
}

fn typed_rows() -> Vec<ProxyRow> {
    live_requests().iter().map(proxy_row_from_tail).collect()
}

pub(crate) fn proxy_row_from_tail(row: &TailRow) -> ProxyRow {
    ProxyRow {
        time: row.time.clone(),
        method: row.method.clone(),
        model: row.model.clone().unwrap_or_default(),
        provider: row.provider.clone(),
        account: row.account.clone(),
        status: Some(row.status),
        attempt: 1,
        latency_ms: Some((row.latency_secs * 1000.0) as u64),
        path: row.path.clone(),
        ..Default::default()
    }
}

/// Per-provider stats derived from durable usage rows. Unknown provider or
/// alias values bucket under "unknown" and are never dropped; rows without a
/// latency field count in requests/failures but stay excluded from
/// percentiles (unknown is never zero).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ProviderStat {
    pub provider: String,
    pub aliases: BTreeMap<String, usize>,
    pub requests: usize,
    pub failures: usize,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
}

pub(crate) fn provider_stats(rows: &[UsageRow]) -> Vec<ProviderStat> {
    struct Bucket {
        requests: usize,
        failures: usize,
        aliases: BTreeMap<String, usize>,
        latencies: Vec<u64>,
    }
    let mut order: Vec<String> = Vec::new();
    let mut buckets: BTreeMap<String, Bucket> = BTreeMap::new();
    for row in rows {
        // Legacy session-meter rows are not proxy requests: never counted.
        if !row.fields.contains_key("sequence") {
            continue;
        }
        let provider = usage_value(row, "provider").filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        let alias = usage_value(row, "alias").filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".to_owned());
        let bucket = buckets.entry(provider.clone()).or_insert_with(|| {
            order.push(provider);
            Bucket { requests: 0, failures: 0, aliases: BTreeMap::new(), latencies: Vec::new() }
        });
        bucket.requests += 1;
        *bucket.aliases.entry(alias).or_default() += 1;
        let failure_status = usage_value(row, "failure_status").filter(|status| status != "0");
        let failed = row.fields.get("failed").and_then(serde_json::Value::as_bool).unwrap_or(false);
        if failed || failure_status.is_some() {
            bucket.failures += 1;
        }
        if let Some(ms) = usage_value(row, "latency_ms").and_then(|value| value.parse::<u64>().ok()) {
            bucket.latencies.push(ms);
        } else if let Some(ns) = usage_value(row, "latency_ns").and_then(|value| value.parse::<u64>().ok()) {
            // The live frank usage dump emits nanoseconds.
            bucket.latencies.push(ns / 1_000_000);
        } else if let Some(secs) = usage_value(row, "latency_secs").and_then(|value| value.parse::<f64>().ok()) {
            bucket.latencies.push((secs * 1000.0) as u64);
        }
    }
    let mut stats: Vec<ProviderStat> = order.into_iter().filter_map(|provider| {
        let bucket = buckets.remove(&provider)?;
        let mut latencies = bucket.latencies;
        latencies.sort_unstable();
        Some(ProviderStat {
            provider,
            aliases: bucket.aliases,
            requests: bucket.requests,
            failures: bucket.failures,
            p50_ms: percentile(&latencies, 0.5),
            p95_ms: percentile(&latencies, 0.95),
        })
    }).collect();
    stats.sort_by(|a, b| b.requests.cmp(&a.requests).then_with(|| a.provider.cmp(&b.provider)));
    stats
}

pub(super) fn percentile(sorted: &[u64], q: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let index = (((sorted.len() - 1) as f64) * q).ceil() as usize;
    sorted.get(index).copied()
}

fn request_body<'a>(bodies: &'a [BodyInfo], row: &ProxyRow) -> Option<&'a BodyInfo> {
    bodies.iter().find(|body| !body.model.is_empty() && body.model == row.model)
}

fn provider_lines(usage: Option<&ProxyUsage>, width: usize) -> Vec<Line<'static>> {
    let mut lines = vec![kit::section_header("Providers & aliases", width, "durable usage"), Line::default()];
    let Some(usage) = usage else {
        lines.push(Line::from(Span::styled("usage snapshot unavailable", Style::default().fg(kit::DIM))));
        return lines;
    };
    if let Some(error) = &usage.usage_error {
        lines.push(Line::from(Span::styled(format!("usage source error: {error}"), Style::default().fg(BAD))));
        return lines;
    }
    let stats = &usage.stats;
    if stats.is_empty() {
        lines.push(Line::from(Span::styled("no provider usage recorded yet", Style::default().fg(kit::DIM))));
        return lines;
    }
    for stat in stats.iter().take(4) {
        let aliases = if stat.aliases.is_empty() {
            "n/a".to_owned()
        } else {
            stat.aliases.iter().map(|(alias, count)| format!("{alias}×{count}")).collect::<Vec<_>>().join(", ")
        };
        let success = if stat.requests == 0 {
            None
        } else {
            Some(1.0 - stat.failures as f64 / stat.requests as f64)
        };
        let health = match success {
            Some(success) if success >= 0.985 => "●",
            Some(success) if success >= 0.97 => "◔",
            _ => "○",
        };
        let label = format!("▍ {} {}", health, stat.provider);
        let latency = match (stat.p50_ms, stat.p95_ms) {
            (Some(p50), Some(p95)) => format!("{p50}/{p95}ms"),
            _ => "n/a".to_owned(),
        };
        let rate = success.map(|success| format!("{:4.1}%", success * 100.0)).unwrap_or_else(|| "n/a".into());
        lines.push(Line::from(Span::styled(
            kit::clip(&format!("{label} · {} req · {rate} ok · p50/p95 {latency} · aliases: {aliases}", stat.requests), width),
            Style::default().fg(Color::Rgb(220, 220, 220)),
        )));
    }
    lines
}

const OK: Color = Color::Rgb(95, 215, 95);
const BAD: Color = Color::Rgb(255, 95, 95);

fn status(code: u16) -> Span<'static> {
    let color = if code < 300 {
        OK
    } else if code == 429 {
        Color::Rgb(255, 135, 0)
    } else {
        BAD
    };
    Span::styled(code.to_string(), Style::default().fg(color))
}

fn request_line(request: &ProxyRow, body: Option<&BodyInfo>, width: usize) -> Line<'static> {
    let mut spans = vec![
        Span::styled("▍", Style::default().fg(Color::Rgb(120, 170, 255))),
        Span::styled(if request.time.is_empty() { "n/a ".to_owned() } else { format!("{} ", request.time) }, Style::default().fg(kit::DIM)),
    ];
    let model = body
        .map(|body| body.model.as_str())
        .filter(|model| !model.is_empty())
        .or(Some(request.model.as_str()))
        .filter(|model| !model.is_empty());
    if let Some(model) = model {
        spans.push(Span::styled(format!("{model} "), Style::default().fg(Color::Rgb(180, 140, 255))));
    }
    if !request.provider.is_empty() {
        let account = if width >= 90 && !request.account.is_empty() { format!(" · {}", request.account) } else { String::new() };
        spans.push(Span::styled(format!("{}{} ", request.provider, account), Style::default().fg(kit::DIM)));
    }
    let Some(status_code) = request.status else {
        return Line::from(Span::styled("n/a (status unknown)", Style::default().fg(kit::DIM)));
    };
    let status_span = status(status_code);
    let latency = match request.latency_ms {
        Some(ms) => format!(" {:>4.0}ms", ms as f64),
        None => "  n/a".to_owned(),
    };
    let tokens = match (request.input_tokens, request.output_tokens) {
        (Some(input), Some(output)) => format!(" {input}/{output}tok"),
        _ => " n/a".to_owned(),
    };
    if width >= 100 {
        spans.push(Span::styled(format!("{} {}", request.method, request.path), Style::default().fg(kit::DIM)));
    }
    let used = spans.iter().map(|span| kit::cell_width(span.content.as_ref())).sum::<usize>();
    let suffix_width = kit::cell_width(&latency) + kit::cell_width(&tokens) + kit::cell_width(status_span.content.as_ref());
    spans.push(Span::raw(" ".repeat(width.saturating_sub(used + suffix_width))));
    spans.push(status_span);
    spans.push(Span::styled(latency, Style::default().fg(kit::DIM)));
    spans.push(Span::styled(tokens, Style::default().fg(kit::DIM)));
    Line::from(spans)
}

fn details(request: Option<&ProxyRow>, width: usize, body: Option<&BodyInfo>) -> Vec<Line<'static>> {
    let mut lines = vec![kit::section_header("Request detail", width, "selected"), Line::default()];
    let Some(request) = request else {
        lines.push(Line::from(Span::styled("No proxy requests in log", Style::default().fg(kit::DIM))));
        return lines;
    };
    let model = body
        .map(|body| body.model.as_str())
        .filter(|model| !model.is_empty())
        .or(Some(request.model.as_str()))
        .filter(|model| !model.is_empty())
        .unwrap_or("n/a");
    let route = if request.method.is_empty() {
        request.path.clone()
    } else {
        format!("{} {}", request.method, request.path)
    };
    for (label, value) in [
        ("Id", "n/a"),
        ("Model", model),
        ("Route", route.as_str()),
    ] {
        lines.push(Line::from(Span::styled(kit::row(label, value, width), Style::default().fg(Color::Rgb(220, 220, 220)))));
    }
    for (label, value) in [("Provider", request.provider.as_str()), ("Account", request.account.as_str())] {
        let value = if value.is_empty() { "-" } else { value };
        lines.push(Line::from(Span::styled(kit::row(label, value, width), Style::default().fg(Color::Rgb(220, 220, 220)))));
    }
    let status_text = request.status.map(|code| code.to_string()).unwrap_or_else(|| "n/a".into());
    let gap = width.saturating_sub(kit::cell_width("Status") + kit::cell_width(&status_text)).max(1);
    let status_span = request.status.map(status).unwrap_or_else(|| Span::styled("n/a", Style::default().fg(kit::DIM)));
    lines.push(Line::from(vec![Span::styled("Status", Style::default().fg(kit::DIM)), Span::raw(" ".repeat(gap)), status_span]));
    lines.push(Line::from(Span::styled(kit::row("Rate limit", "n/a · reset n/a", width), Style::default().fg(Color::Rgb(220, 220, 220)))));
    lines.push(Line::default());
    lines.push(kit::section_header("Retry timeline", width, ""));
    lines.push(Line::from(Span::styled(
        if request.attempt > 1 { format!("attempt {} of this request", request.attempt) } else { "n/a (no attempt sidecar in proxy log)".to_owned() },
        Style::default().fg(kit::DIM),
    )));
    lines.push(Line::default());
    lines.push(kit::section_header("Error body", width, ""));
    lines.push(Line::from(Span::styled("n/a (body not present in proxy log)", Style::default().fg(kit::DIM))));
    lines
}

fn endpoint_lines(rows: &[ProxyRow], width: usize, limit: usize) -> Vec<Line<'static>> {
    let mut endpoints: BTreeMap<(String, String), Vec<&ProxyRow>> = BTreeMap::new();
    for row in rows {
        endpoints.entry((row.method.clone(), row.path.clone())).or_default().push(row);
    }
    let mut lines = vec![kit::section_header("Endpoints", width, &format!("last {} requests", rows.len()))];
    if endpoints.is_empty() {
        lines.push(Line::from(Span::styled("n/a (no proxy requests in log)", Style::default().fg(kit::DIM))));
    }
    for ((method, path), endpoint_rows) in endpoints.into_iter().take(limit) {
        let count = endpoint_rows.len();
        let success = endpoint_rows.iter().filter(|row| row.status.is_some_and(|status| (200..300).contains(&status))).count() as f64 / count as f64;
        let mut latencies: Vec<u64> = endpoint_rows.iter().filter_map(|row| row.latency_ms).collect();
        latencies.sort_unstable();
        let p50 = percentile(&latencies, 0.5).unwrap_or(0);
        let p95 = percentile(&latencies, 0.95).unwrap_or(0);
        let bar_width = 10_usize.min((width / 10).max(3));
        let label = format!("▍ {method} {path}");
        let health = if success >= 0.985 { "●" } else if success >= 0.97 { "◔" } else { "○" };
        let stats_text = format!(" {:4.1}% {:4}/{:4}ms · {} in", success * 100.0, p50, p95, count);
        // Reserve exactly what the health dot, bar, and stats need so the
        // full method+path label survives clipping.
        let label_width = width.saturating_sub(bar_width + kit::cell_width(&stats_text) + 3);
        let mut spans = vec![Span::styled(kit::clip(&label, label_width), Style::default().fg(Color::Rgb(180, 140, 255))), Span::raw(" "), Span::styled(health, kit::heat(success)), Span::raw(" ")];
        spans.extend(kit::bar(success, bar_width, &kit::HEAT).spans);
        spans.push(Span::styled(stats_text, kit::heat(success)));
        lines.push(Line::from(spans));
    }
    lines
}

fn usage_value(row: &UsageRow, key: &str) -> Option<String> {
    let value = row.fields.get(key)?;
    value.as_str().map(str::to_owned).or_else(|| {
        if value.is_number() { Some(value.to_string()) } else { None }
    })
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let cache = ProxyCache::start();
    let usage = cache.usage_snapshot();
    let bodies = cache.bodies_snapshot();
    let mut rows = tail_rows();
    let show_management = SHOW_MANAGEMENT.with(Cell::get);
    let hidden_management_count = if show_management {
        0
    } else {
        let before = rows.len();
        rows.retain(|row| !row.path.contains("/v0/management/"));
        before - rows.len()
    };
    let selected = SELECTED.with(Cell::get);
    let visible: Vec<&ProxyRow> = rows.iter().rev().take(30).collect();
    let selected_row = visible.get(selected).copied();
    let width = usize::from(area.width);
    let mut lines = vec![kit::section_header("Proxy", width, "provider traffic live"), Line::default()];
    if usage.is_none() {
        lines.push(Line::from(Span::styled("Loading proxy data…", Style::default().fg(kit::DIM))));
    }
    lines.push(Line::from(Span::styled(
        format!("{hidden_management_count} management endpoint rows hidden · h to toggle"),
        Style::default().fg(kit::DIM),
    )));
    lines.push(Line::default());
    lines.push(kit::section_header("Quota", width, ""));
    lines.push(Line::from(Span::styled("quota: needs management key", Style::default().fg(kit::DIM))));
    lines.push(Line::default());
    lines.extend(provider_lines(usage.as_deref(), width));
    lines.push(Line::default());
    if width >= 100 {
        let left_width = (width - 3) / 2;
        let mut left = endpoint_lines(&rows, left_width, rows.len().min(4));
        left.push(Line::default());
        left.push(kit::section_header("Tail", left_width, if PAUSED.with(Cell::get) { "paused" } else { "live" }));
        if visible.is_empty() {
            left.push(Line::from(Span::styled("No proxy requests in log", Style::default().fg(kit::DIM))));
        }
        for row in visible.iter().take(12) {
            left.push(request_line(row, request_body(&bodies, row), left_width));
        }
        let selected_body = selected_row.and_then(|row| request_body(&bodies, row));
        let right = details(selected_row, left_width, selected_body);
        for index in 0..left.len().max(right.len()) {
            let mut spans = left.get(index).map(|line| line.spans.clone()).unwrap_or_default();
            let used = spans.iter().map(|span| kit::cell_width(span.content.as_ref())).sum::<usize>();
            spans.push(Span::raw(" ".repeat(left_width.saturating_sub(used))));
            spans.push(Span::raw("   "));
            if let Some(line) = right.get(index) { spans.extend(line.spans.clone()); }
            lines.push(Line::from(spans));
        }
    } else {
        let mut endpoints = endpoint_lines(&rows, width, rows.len().min(4));
        lines.append(&mut endpoints);
        lines.push(kit::section_header("Tail", width, if PAUSED.with(Cell::get) { "paused" } else { "live" }));
        if visible.is_empty() {
            lines.push(Line::from(Span::styled("No proxy requests in log", Style::default().fg(kit::DIM))));
        }
        for row in visible.iter().take(12) {
            lines.push(request_line(row, request_body(&bodies, row), width));
        }
        let selected_body = selected_row.and_then(|row| request_body(&bodies, row));
        lines.extend(details(selected_row, width, selected_body).into_iter().skip(1));
    }
    lines.push(Line::from(Span::styled("j/k select · p pause · e last error", Style::default().fg(kit::DIM))));
    frame.render_widget(Paragraph::new(lines), area);
}

pub fn handle_key(key: KeyCode) -> bool {
    match key {
        KeyCode::Char('h') => SHOW_MANAGEMENT.with(|show| show.set(!show.get())),
        KeyCode::Char('j') | KeyCode::Down => SELECTED.with(|selected| selected.set(selected.get().saturating_add(1).min(29))),
        KeyCode::Char('k') | KeyCode::Up => SELECTED.with(|selected| selected.set(selected.get().saturating_sub(1))),
        KeyCode::Char('p') => {
            let paused = !PAUSED.with(Cell::get);
            PAUSED.with(|state| state.set(paused));
            FROZEN.with(|frozen| *frozen.borrow_mut() = if paused { Some(typed_rows()) } else { None });
        }
        KeyCode::Char('e') => {
            let mut rows = tail_rows();
            if !SHOW_MANAGEMENT.with(Cell::get) {
                rows.retain(|row| !row.path.contains("/v0/management/"));
            }
            let visible: Vec<&ProxyRow> = rows.iter().rev().take(30).collect();
            let first_error = visible.iter().position(|row| row.status.is_some_and(|status| status >= 400)).unwrap_or(0);
            SELECTED.with(|selected| selected.set(first_error.min(29)));
            return true;
        }
        _ => return false,
    }
    true
}

 