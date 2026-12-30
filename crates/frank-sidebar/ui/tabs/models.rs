use std::sync::{LazyLock, Mutex};

use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::ui::kit;
use crate::panel_data::usage_db as usage_db;

const TEXT: ratatui::style::Color = ratatui::style::Color::Indexed(252);

#[derive(Clone, Default)]
pub struct ModelStats {
    pub calls: u64,
    pub failures: u64,
    pub failures_unknown: bool,
    pub input_tokens: u64,
    pub input_tokens_unknown: bool,
    pub output_tokens: u64,
    pub output_tokens_unknown: bool,
    pub ttft_ns: Vec<u64>,
    pub latency_ns: Vec<u64>,
    /// Latest prompt tokens for this model (`input_tokens` + `cached_tokens`).
    pub latest_prompt: Option<u64>,
    pub latest_time: String,
    /// Roles and seats whose resolved model id is this row.
    pub seats: u32,
}

/// Model catalog from `~/.frank/models.toml`, parsed with the existing
/// Frank catalog parser `model_catalog`.
#[derive(Clone, Debug, PartialEq)]
pub enum Catalog {
    Ok(Box<crate::model_catalog::ModelsFile>),
    /// File absent, or HOME unset (`model_catalog::models_path`).
    Missing,
    /// Read or parse failure. The tab re-reads the file to surface it
    /// explicitly instead of silently showing no catalog.
    Error(String),
}

fn load_catalog() -> Catalog {
    load_catalog_from(crate::model_catalog::models_path().as_deref())
}

/// Catalog load with an explicit path (or `None` for no path), so tests
/// can drive the missing/file/parse states without touching HOME.
/// `Some(path)` for an absent file yields `Catalog::Missing`.
fn load_catalog_from(models_toml: Option<&std::path::Path>) -> Catalog {
    use crate::model_catalog as catalog;
    let Some(path) = models_toml else {
        return Catalog::Missing;
    };
    if !path.exists() {
        return Catalog::Missing;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => match toml::from_str::<catalog::ModelsFile>(&text) {
            Ok(file) => Catalog::Ok(Box::new(file)),
            Err(error) => Catalog::Error(format!("parse error: {error}")),
        },
        Err(error) => Catalog::Error(format!("unreadable: {error}")),
    }
}

pub type ModelCache = (
    Vec<(String, ModelStats)>,
    Option<String>,
    bool,
    Catalog,
);

fn model_cache() -> &'static Mutex<Option<ModelCache>> {
    static CACHE: LazyLock<Mutex<Option<ModelCache>>> = LazyLock::new(|| Mutex::new(None));
    &CACHE
}

/// Replaces the whole cache with one a caller already built, which is how the tab draws a catalog
/// read somewhere other than this module's files. The entry `warm` writes is the same shape, so an
/// old caller sees no difference.
pub fn publish(cache: ModelCache) {
    *model_cache().lock().expect("models cache poisoned") = Some(cache);
}

fn load_models() -> ModelCache {
    let catalog = load_catalog();
    let counts = match seat_counts(&catalog) {
        Ok(counts) => counts,
        Err(error) => return (Vec::new(), None, false, Catalog::Error(error)),
    };
    let snapshot = usage_db::snapshot(&usage_db::start(None));
    let mut models = aggregate_requests(&snapshot);
    if let Catalog::Ok(file) = &catalog {
        for name in catalog_model_ids_with_providers(file) {
            models.entry(name).or_default();
        }
    }
    for (name, stats) in models.iter_mut() {
        stats.seats = seats_for(&counts, name);
    }
    let mut models: Vec<_> = models.into_iter().collect();
    models.sort_by(|(left_name, left), (right_name, right)| {
        right
            .input_tokens
            .saturating_add(right.output_tokens)
            .cmp(&left.input_tokens.saturating_add(left.output_tokens))
            .then_with(|| left_name.cmp(right_name))
    });
    (
        models,
        snapshot.source_mtime.clone(),
        snapshot.loaded,
        catalog,
    )
}

fn aggregate_requests(snapshot: &usage_db::UsageSnapshot) -> std::collections::HashMap<String, ModelStats> {
    let mut models = std::collections::HashMap::<String, ModelStats>::new();
    for row in &snapshot.dump.requests {
        let Some(model) = row.fields.get("model").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let stats = models.entry(model.to_owned()).or_default();
        stats.calls += 1;
        collect_duration(row, "ttft_ns", "ttft_ms", &mut stats.ttft_ns);
        collect_duration(row, "latency_ns", "latency_ms", &mut stats.latency_ns);
        let failed = row.fields.get("failed").and_then(serde_json::Value::as_bool)
            .or_else(|| row.fields.get("failure_status").and_then(|status| {
                status.as_u64()
                    .or_else(|| status.as_i64().and_then(|n| u64::try_from(n).ok()))
                    .or_else(|| status.as_str().and_then(|text| text.parse().ok()))
                    .map(|status| status != 0)
            }));
        if let Some(failed) = failed {
            if failed { stats.failures += 1; }
        } else {
            stats.failures_unknown = true;
        }
        stats.input_tokens_unknown |= row.missing.iter().any(|field| field == "input_tokens")
            || row.fields.get("input_tokens").and_then(serde_json::Value::as_u64).is_none();
        stats.output_tokens_unknown |= row.missing.iter().any(|field| field == "output_tokens")
            || row.fields.get("output_tokens").and_then(serde_json::Value::as_u64).is_none();
        stats.input_tokens += token_count(row, "input_tokens");
        stats.output_tokens += token_count(row, "output_tokens");
        note_latest_prompt(stats, row);
    }
    models
}

/// Warm the Models source cache once when its tab first becomes visible.
pub fn warm() {
    static WARMER: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    WARMER.get_or_init(|| {
        std::thread::spawn(|| {
            crate::ui::tab_gate::wait_visible("Models");
            let fresh = load_models();
            *model_cache().lock().expect("models cache poisoned") = Some(fresh);
        });
    });
}

fn rates() -> &'static crate::rates::RateTable {
    static RATES: LazyLock<crate::rates::RateTable> = LazyLock::new(|| {
        crate::rates::load_rates().expect("model rates are valid")
    });
    &RATES
}

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    let parts = Layout::vertical([Constraint::Percentage(60), Constraint::Percentage(40)]).split(area);
    render_body(frame, parts[0]);
    super::providers::render(frame, parts[1], super::Pane::Embedded);
}

/// Switches the Roles view on once, the first time either Roles surface draws.
pub(crate) fn ensure_roles_mode() {
    static INITIALIZED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !INITIALIZED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        publish_catalog_to_roles();
        super::models_roles_view::roles_mode().store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn render_body(frame: &mut Frame<'_>, area: Rect) {
    ensure_roles_mode();
    if super::models_roles_view::roles_mode().load(std::sync::atomic::Ordering::Relaxed) {
        super::models_roles_view::render(frame, area);
        return;
    }
    let width = usize::from(area.width);
    let cached = model_cache().lock().expect("models cache poisoned").clone();
    let mut lines = vec![kit::section_header("Models", width, "status · p50 · ok · $/Mtok")];
    lines.push(Line::default());
    let Some((models, _source_mtime, loaded, catalog)) = cached else {
        lines.push(Line::from(Span::styled(
            "Loading model usage…",
            Style::default().fg(kit::DIM),
        )));
        frame.render_widget(Paragraph::new(lines), area);
        return;
    };
    if !loaded {
        lines.push(Line::from(Span::styled(
            "Loading model usage…",
            Style::default().fg(kit::DIM),
        )));
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }
    match &catalog {
        Catalog::Ok(file) => {
            if file.models.is_empty() {
                lines.push(catalog_line(
                    "catalog: no [models.*] entries in ~/.frank/models.toml",
                ));
            }
        }
        Catalog::Missing => lines.push(catalog_line(
            "catalog: ~/.frank/models.toml missing (frank_config::models)",
        )),
        Catalog::Error(reason) => lines.push(catalog_line(&format!(
            "catalog: ~/.frank/models.toml {reason} (frank_config::models)"
        ))),
    }
    if models.is_empty() {
        lines.push(Line::from(Span::styled(
            "No per-model usage data",
            Style::default().fg(kit::DIM),
        )));
    }
    let mut models = models;
    models.sort_by(|(left_name, left), (right_name, right)| {
        let provider_order = provider_order(model_provider(left_name))
            .cmp(&provider_order(model_provider(right_name)));
        if provider_order != std::cmp::Ordering::Equal {
            return provider_order;
        }
        let left_tokens = u128::from(left.input_tokens) + u128::from(left.output_tokens);
        let right_tokens = u128::from(right.input_tokens) + u128::from(right.output_tokens);
        right_tokens
            .cmp(&left_tokens)
            .then_with(|| left_name.cmp(right_name))
    });
    let mut last_provider = None;
    let models_slice = models.clone();
    for (offset, (model, stats)) in models.into_iter().enumerate() {
        let provider = model_provider(&model);
        if last_provider != Some(provider) {
            if last_provider.is_some() {
                lines.push(Line::from(""));
            }
            let provider_color = provider_color(provider);
            let heat = provider_heat(&catalog, provider, &models_slice[offset..]);
            lines.push(Line::from(vec![
                Span::styled("▍", Style::default().fg(provider_color)),
                Span::styled(
                    provider,
                    Style::default()
                        .fg(provider_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {}", provider_heat_caption(heat)), Style::default().fg(kit::DIM)),
            ]));
            if let Some(used) = heat.filter(|value| *value > 0.0) {
                lines.push(kit::bar(used, width.saturating_sub(2), &kit::HEAT));
            }
            last_provider = Some(provider);
        }
        let success = if stats.failures_unknown || stats.calls == 0 {
            None
        } else {
            Some(100.0 * (stats.calls.saturating_sub(stats.failures)) as f64 / stats.calls as f64)
        };
        let (glyph, label, status_color) = if stats.calls == 0 {
            // Catalog-declared model with no recorded usage.
            ("●", "no usage", kit::DIM)
        } else {
            match success {
                Some(percent) if percent < 95.0 => {
                    ("✗", "errors", ratatui::style::Color::Indexed(203))
                }
                Some(percent) if percent < 99.0 => {
                    ("◐", "near limit", ratatui::style::Color::Indexed(220))
                }
                Some(_) => ("●", "ok", ratatui::style::Color::Indexed(78)),
                None => ("●", "n/a", kit::DIM),
            }
        };
        let success_text =
            success.map_or_else(|| "n/a".to_owned(), |percent| format!("{percent:.1}%"));
        let ok_color = match success {
            Some(percent) if percent >= 99.0 => ratatui::style::Color::Indexed(78),
            Some(percent) if percent >= 97.0 => ratatui::style::Color::Indexed(220),
            Some(_) => ratatui::style::Color::Indexed(203),
            None => kit::DIM,
        };
        let prices = rates()
            .price_per_1k(&model)
            .map(|(input, output)| (input * 1000.0, output * 1000.0));
        let (input_price, output_price) = prices.map_or_else(
            || ("n/a".to_owned(), "n/a".to_owned()),
            |(input, output)| (format!("${input:.2}"), format!("${output:.2}")),
        );
        let p50 = format_p50(&stats.latency_ns);
        let ctx = ctx_text(&catalog, &model);
        let p50_text = format!("{p50:>6}");
        let ok_text = format!("{success_text:>6}");
        let left_width = 4 + kit::cell_width(&model);
        let right_width = 6 + 1 + 6;
        let gap = width.saturating_sub(left_width + right_width).max(1);
        lines.push(Line::from(vec![
            Span::styled(format!("  {glyph} "), Style::default().fg(status_color)),
            Span::styled(
                model,
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(gap)),
            Span::styled(p50_text, Style::default().fg(kit::DIM)),
            Span::raw(" "),
            Span::styled(ok_text, Style::default().fg(ok_color)),
        ]));
        let detail = format!("    {ctx} · {input_price}/{output_price} · {}", seat_text(stats.seats));
        let mut detail_spans = vec![Span::styled(detail.clone(), Style::default().fg(kit::DIM))];
        if label != "ok" {
            let label_width = kit::cell_width(label);
            let detail_gap = width
                .saturating_sub(kit::cell_width(&detail) + label_width)
                .max(1);
            detail_spans.push(Span::raw(" ".repeat(detail_gap)));
            detail_spans.push(Span::styled(label.to_owned(), Style::default().fg(status_color)));
        }
        lines.push(Line::from(detail_spans));
    }
    lines.push(Line::from(Span::styled(
        "Roles: r · edit selected role: Enter",
        Style::default().fg(kit::DIM),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

fn catalog_line(text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_owned(),
        Style::default().fg(kit::DIM),
    ))
}

/// Declared context window from the `~/.frank/models.toml` catalog
/// (`model_catalog::ModelsFile::context_window`), with the
/// explicit not-in-catalog state when the model has no entry.
fn ctx_text(catalog: &Catalog, model: &str) -> String {
    match catalog {
        Catalog::Ok(file) => file
            .context_window(model)
            .map_or_else(
                || "ctx not in catalog".to_owned(),
                |ctx| format!("ctx {ctx}"),
            ),
        Catalog::Missing => "ctx catalog missing".to_owned(),
        Catalog::Error(_) => "ctx catalog error".to_owned(),
    }
}

/// `file.context_window` on the id, then on each shorter suffix after a `/`, because catalog keys carry no provider prefix.
fn catalog_context(file: &crate::model_catalog::ModelsFile, model: &str) -> Option<u64> {
    if let Some(window) = file.context_window(model) {
        return Some(window);
    }
    model.match_indices('/').find_map(|(index, _)| file.context_window(&model[index + 1..]))
}

/// The context window as the Roles detail form prints it, from the catalog helpers above.
pub(crate) fn model_context_label(model: &str) -> String {
    let catalog = cached_catalog();
    match catalog {
        Catalog::Ok(file) => catalog_context(&file, model).map_or_else(
            || "ctx not in catalog".to_owned(),
            |window| {
                if window >= 1000 {
                    format!("{}k context", window / 1000)
                } else {
                    format!("{window} context")
                }
            },
        ),
        Catalog::Missing => "ctx catalog missing".to_owned(),
        Catalog::Error(_) => "ctx catalog error".to_owned(),
    }
}

/// The warm Models cache's catalog when it has one, else a fresh `load_catalog` (no publish).
fn cached_catalog() -> Catalog {
    let warm = model_cache().lock().expect("models cache poisoned").as_ref().map(|cache| cache.3.clone());
    warm.unwrap_or_else(load_catalog)
}

fn seat_text(seats: u32) -> String {
    if seats == 0 {
        "n/a seats".to_owned()
    } else if seats == 1 {
        "1 seat".to_owned()
    } else {
        format!("{seats} seats")
    }
}

fn provider_heat_caption(used: Option<f64>) -> String {
    used.filter(|value| *value > 0.0)
        .map(|value| format!("window {:.0}% used", value * 100.0))
        .unwrap_or_else(|| "credit".to_owned())
}

fn model_key(model: &str) -> String {
    let trimmed = model.trim().trim_start_matches("cli-proxy/");
    trimmed.split(':').next().unwrap_or(trimmed).to_ascii_lowercase()
}

fn same_model(left: &str, right: &str) -> bool {
    let left = model_key(left);
    let right = model_key(right);
    !left.is_empty() && (left == right || left.ends_with(&format!("/{right}")) || right.ends_with(&format!("/{left}")))
}

/// Seat count is the number of `[roles.*]` and `[seats.*]` entries whose
/// resolved model is this id. Frank's own catalog wins. The omp
/// `modelRoles` table is the fallback when that catalog has no role rows.
fn seat_counts(catalog: &Catalog) -> Result<std::collections::HashMap<String, u32>, String> {
    let mut counts = std::collections::HashMap::<String, u32>::new();
    if let Catalog::Ok(file) = catalog
        && (!file.roles.is_empty() || !file.seats.is_empty()) {
            let daemon = match file.defaults.daemon.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
                Some(model) => model.to_owned(),
                None => crate::model_catalog::daemon_model()?,
            };
            let resolved = |explicit: Option<&str>, named_role: Option<&str>| -> String {
                explicit.map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned)
                    .or_else(|| named_role.and_then(|name| file.roles.get(name)).and_then(|role| role.model.as_deref()).map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned))
                    .unwrap_or_else(|| daemon.clone())
            };
            for role in file.roles.values() {
                let model = resolved(role.model.as_deref(), None);
                *counts.entry(model).or_default() += 1;
            }
            for seat in file.seats.values() {
                let model = resolved(seat.model.as_deref(), seat.role.as_deref());
                *counts.entry(model).or_default() += 1;
            }
            return Ok(counts);
        }
    Ok(counts)
}

fn seats_for(counts: &std::collections::HashMap<String, u32>, model: &str) -> u32 {
    counts.iter().filter(|(name, _)| same_model(name, model)).map(|(_, n)| *n).sum()
}

fn prompt_tokens(row: &usage_db::UsageRow) -> Option<u64> {
    let input = row.fields.get("input_tokens").and_then(serde_json::Value::as_u64);
    let cached = row.fields.get("cached_tokens").and_then(serde_json::Value::as_u64);
    match (input, cached) {
        (None, None) => None,
        (input, cached) => Some(input.unwrap_or(0).saturating_add(cached.unwrap_or(0))),
    }
}

fn window_fraction(prompt: Option<u64>, window: Option<u64>) -> Option<f64> {
    let (prompt, window) = (prompt?, window.filter(|n| *n > 0)?);
    Some((prompt as f64 / window as f64).clamp(0.0, 1.0))
}
fn note_latest_prompt(stats: &mut ModelStats, row: &usage_db::UsageRow) {
    let Some(prompt) = prompt_tokens(row) else { return };
    let time = row.fields.get("time").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
    if stats.latest_prompt.is_none() || time >= stats.latest_time {
        stats.latest_prompt = Some(prompt);
        stats.latest_time = time;
    }
}

fn provider_heat(catalog: &Catalog, provider: &str, rows: &[(String, ModelStats)]) -> Option<f64> {
    rows.iter()
        .take_while(|(model, _)| model_provider(model) == provider)
        .filter_map(|(model, stats)| {
            let window = match catalog {
                Catalog::Ok(file) => file.context_window(model).or_else(|| crate::model_catalog::context_window_for(model)),
                _ => crate::model_catalog::context_window_for(model),
            };
            window_fraction(stats.latest_prompt, window)
        })
        .max_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal))
}

/// Every model id the catalog can resolve: `[defaults] global/daemon`,
/// each `[roles.X]` model + fallbacks, each `[seats.X]` model +
/// fallbacks (`model_catalog::ModelsFile` fields, deduplicated,
/// blank values skipped). This is the observable list even when the
/// file has no `[models.*]` detail entries.
pub fn catalog_model_ids(file: &crate::model_catalog::ModelsFile) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut push = |value: Option<&String>| {
        if let Some(value) = value {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                seen.insert(trimmed.to_owned());
            }
        }
    };
    push(file.defaults.global.as_ref());
    push(file.defaults.daemon.as_ref());
    for role in file.roles.values() {
        push(role.model.as_ref());
        role.fallbacks.iter().for_each(|f| push(Some(f)));
    }
    for seat in file.seats.values() {
        push(seat.model.as_ref());
        seat.fallbacks.iter().flatten().for_each(|f| push(Some(f)));
    }
    seen.into_iter().collect()
}

/// Every id `/model` accepts: [`catalog_model_ids`], each `[models.*]` entry
/// and each provider descriptor's model list.
pub fn catalog_model_ids_with_providers(file: &crate::model_catalog::ModelsFile) -> Vec<String> {
    let mut known: std::collections::BTreeSet<String> = catalog_model_ids(file).into_iter().collect();
    known.extend(file.models.keys().cloned());
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        for descriptor in frank_commands::provider_admin::descriptors(std::path::Path::new(&home)).0 {
            known.extend(descriptor.models);
        }
    }
    known.into_iter().collect()
}

fn provider_order(provider: &str) -> u8 {
    match provider {
        "claude" => 0,
        "codex" => 1,
        "openrouter" => 2,
        "deepseek" => 3,
        _ => 4,
    }
}

fn model_provider(model: &str) -> &'static str {
    let model = model.to_ascii_lowercase();
    if model.starts_with("claude") {
        "claude"
    } else if model.starts_with("gpt-")
        || model.starts_with("codex")
        || model.starts_with("o1")
        || model.starts_with("o3")
    {
        "codex"
    } else if model.starts_with("deepseek") {
        "deepseek"
    } else {
        "openrouter"
    }
}

/// The provider segment of a model id: the text before the first `/`, or `-` when the id has none.
pub(crate) fn model_provider_label(model: &str) -> String {
    model.split_once('/').map_or_else(|| "-".to_owned(), |(provider, _)| provider.to_owned())
}

fn provider_color(provider: &str) -> ratatui::style::Color {
    match provider {
        "claude" => ratatui::style::Color::Indexed(203),
        "codex" => ratatui::style::Color::Indexed(117),
        "deepseek" => ratatui::style::Color::Indexed(78),
        _ => ratatui::style::Color::Indexed(177),
    }
}

fn token_count(row: &usage_db::UsageRow, field: &str) -> u64 {
    row.fields
        .get(field)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

fn collect_duration(row: &usage_db::UsageRow, ns_field: &str, ms_field: &str, values: &mut Vec<u64>) {
    if let Some(value) = row.fields.get(ns_field).and_then(serde_json::Value::as_u64) {
        values.push(value);
    } else if let Some(value) = row.fields.get(ms_field).and_then(serde_json::Value::as_u64) {
        values.push(value.saturating_mul(1_000_000));
    }
}

fn format_p50(values: &[u64]) -> String {
    if values.is_empty() {
        return "—".to_owned();
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let ns = sorted[(sorted.len() - 1) / 2];
    if ns >= 1_000_000_000 {
        format!("{:.2}s", ns as f64 / 1_000_000_000.0)
    } else if ns >= 1_000_000 {
        format!("{}ms", ns / 1_000_000)
    } else {
        format!("{}µs", ns / 1_000)
    }
}
fn publish_catalog_to_roles() {
    use std::collections::{BTreeMap, BTreeSet};

    let catalog = load_catalog();
    let known = match &catalog {
        Catalog::Ok(file) => {
            catalog_model_ids_with_providers(file)
        }
        Catalog::Missing | Catalog::Error(_) => Vec::new(),
    };
    let configured: BTreeSet<String> = match &catalog {
        Catalog::Ok(file) => file.models.keys().cloned().collect(),
        Catalog::Missing | Catalog::Error(_) => BTreeSet::new(),
    };
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for model in &known {
        grouped.entry(model_provider(model).to_owned()).or_default().push(model.clone());
    }
    let providers = grouped.into_iter().map(|(name, models)| {
        super::models_roles_view::ProviderEntry {
            configured: models.iter().any(|model| configured.contains(model)),
            name,
            models,
        }
    }).collect();
    super::models_roles_view::set_catalog(providers, known);
}
pub fn handle_key(key: KeyCode) -> bool {
    // The redesign's Models tab is the docked Roles body alone, so its keys stay on the Roles view and `r` never leaves it.
    if crate::ui::strip::is_redesign() {
        return super::models_roles_view::handle_key(key);
    }
    let roles = super::models_roles_view::roles_mode();
    if roles.load(std::sync::atomic::Ordering::Relaxed) {
        if key == KeyCode::Char('r') && !super::models_roles_view::editing() {
            roles.store(false, std::sync::atomic::Ordering::Relaxed);
            return true;
        }
        return super::models_roles_view::handle_key(key);
    }

    match key {
        KeyCode::Char('r') => {
            publish_catalog_to_roles();
            roles.store(true, std::sync::atomic::Ordering::Relaxed);
            true
        }
        KeyCode::Enter => {
            publish_catalog_to_roles();
            roles.store(true, std::sync::atomic::Ordering::Relaxed);
            super::models_roles_view::handle_key(key)
        }
        _ => false,
    }
}
