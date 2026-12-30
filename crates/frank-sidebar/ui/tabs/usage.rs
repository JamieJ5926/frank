use std::cell::Cell;

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use serde_json::Value;

use crate::ui::kit;
use crate::ui::redesign::usage::{now_ms, reset_text};
use crate::panel_data::usage_db::{self, UsageRow, UsageSnapshot};

#[path = "usage_tokens.rs"]
pub(crate) mod usage_tokens;
#[path = "usage_graph.rs"]
pub(crate) mod usage_graph;
#[path = "usage_graph_bars.rs"]
pub(crate) mod usage_graph_bars;
#[path = "usage_graph_line.rs"]
mod usage_graph_line;
#[path = "usage_graph_spark.rs"]
mod usage_graph_spark;
#[path = "usage_graph_gauge.rs"]
mod usage_graph_gauge;
mod runs_out;
use runs_out::{day_spend_rows, plan_limit_rows, summary_rows};

thread_local! {
    static THEME: Cell<usize> = const { Cell::new(0) };
    static SPEND_VIEW: Cell<usize> = const { Cell::new(0) };
}

/// The Who spent table's grouping, stepped by `v`: by seat, then by model.
#[derive(Clone, Copy)]
pub(super) enum SpendView {
    Seat,
    Model,
}

const SPEND_VIEWS: [SpendView; 2] = [SpendView::Seat, SpendView::Model];

/// The Who spent grouping now: by seat until `v` steps it to by model.
pub(super) fn spend_view() -> SpendView {
    SPEND_VIEW.with(|step| SPEND_VIEWS[step.get() % SPEND_VIEWS.len()])
}

/// Steps the Who spent grouping to the next view: Seat, Model, then Seat again.
fn cycle_spend_view() {
    SPEND_VIEW.with(|step| step.set((step.get() + 1) % SPEND_VIEWS.len()));
}

#[derive(Clone, Copy)]
pub(crate) struct Theme {
    pub(crate) text: Color,
    pub(crate) dim: Color,
    pub(crate) header: Color,
    pub(crate) line: Color,
    pub(crate) ok: Color,
    pub(crate) bad: Color,
}

const THEMES: [Theme; 2] = [
    Theme {
        text: Color::Indexed(252),
        dim: Color::Indexed(245),
        header: Color::Indexed(117),
        line: Color::Indexed(240),
        ok: Color::Indexed(78),
        bad: Color::Indexed(203),
    },
    Theme {
        text: Color::Indexed(188),
        dim: Color::Indexed(103),
        header: Color::Indexed(110),
        line: Color::Indexed(59),
        ok: Color::Indexed(114),
        bad: Color::Indexed(167),
    },
];

pub fn render(frame: &mut Frame<'_>, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = THEMES[THEME.with(Cell::get) % THEMES.len()];
    let snapshot = cached_snapshot();
    let source = crate::ui::plan_quota::current_source();
    let mut accounts = accounts_rows(&source, theme, area.width as usize);
    let mut area = area;
    if !accounts.is_empty() {
        accounts.push(Line::default());
        let height = u16::try_from(accounts.len()).unwrap_or(u16::MAX).min(area.height);
        frame.render_widget(Paragraph::new(accounts), Rect { height, ..area });
        area = Rect {
            y: area.y + height,
            height: area.height - height,
            ..area
        };
    }
    let area = super::usage_pie::render_block(frame, area, &snapshot, theme.text);
    let area = match crate::ui::config::token_usage() {
        Some(view) => usage_tokens::render_block(frame, area, &view, theme),
        None => area,
    };
    let (rows, gauges) = usage_rows(
        &snapshot,
        &source,
        &crate::ui::proxy_log::live_requests(),
        theme,
        area.width as usize,
    );
    frame.render_widget(Paragraph::new(rows), area);
    for g in gauges {
        // The bar's first cell is g.x. LineGauge leaves the column after its (empty) label unpainted,
        // so the rect starts one column before the bar and is one cell wider.
        let width = g.width.min(area.width.saturating_sub(g.x));
        if (g.row as u16) < area.height && width > 0 {
            frame.render_widget(
                ratatui::widgets::LineGauge::default()
                    .ratio(g.ratio)
                    .label("")
                    .filled_style(g.style)
                    .unfilled_style(Style::default().fg(theme.dim)),
                Rect {
                    x: area.x + g.x - 1,
                    y: area.y + g.row as u16,
                    width: width + 1,
                    height: 1,
                },
            );
        }
    }
}
fn cached_snapshot() -> std::sync::Arc<UsageSnapshot> {
    usage_db::snapshot(&usage_db::start(None))
}

pub fn handle_key(key: KeyCode) -> bool {
    match key {
        KeyCode::Char('t') => {
            THEME.with(|theme| theme.set(theme.get().wrapping_add(1)));
            true
        }
        KeyCode::Char('n') => {
            usage_graph::cycle_graph();
            true
        }
        KeyCode::Char('r') => {
            usage_graph::cycle_range();
            true
        }
        KeyCode::Char('v') => {
            cycle_spend_view();
            true
        }
        _ => false,
    }
}

pub(super) fn number(row: &UsageRow, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        row.fields.get(*key).and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
    })
}

pub(super) fn text<'a>(row: &'a UsageRow, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| row.fields.get(*key).and_then(Value::as_str))
}
/// A journal row's model tokens: input + cached + output. None when any of the three is missing.
pub(super) fn row_model_tokens(row: &UsageRow) -> Option<u64> {
    Some(
        number(row, &["input_tokens", "inputTokens", "prompt_tokens"])?
            + number(row, &["cached_tokens"])?
            + number(row, &["output_tokens", "outputTokens", "completion_tokens"])?,
    )
}

fn heading(title: &str, width: usize, right: &str, theme: Theme) -> Line<'static> {
    let right_width = if right.is_empty() {
        0
    } else {
        kit::cell_width(right) + 1
    };
    let rule_width = width
        .saturating_sub(kit::cell_width(title) + 1 + right_width)
        .max(1);
    let mut spans = vec![
        Span::styled(
            format!("{title} "),
            Style::default()
                .fg(theme.header)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("─".repeat(rule_width), Style::default().fg(theme.line)),
    ];
    if !right.is_empty() {
        spans.push(Span::styled(
            format!(" {right}"),
            Style::default().fg(theme.dim),
        ));
    }
    Line::from(spans)
}

pub(super) fn format_tokens_u64(value: u64) -> String {
    if value >= 1_000_000_000 {
        format!("{:.1}B", value as f64 / 1e9)
    } else if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1e6)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

/// Four places under one cent, two from there up: the rule the footer and the panel's cost draw follow.
pub(super) fn cost_text(usd: f64) -> String {
    if usd >= 0.01 { format!("${usd:.2}") } else { format!("${usd:.4}") }
}

struct PlanGauge {
    row: usize,
    x: u16,
    width: u16,
    ratio: f64,
    style: Style,
}

fn usage_rows(
    snapshot: &usage_db::UsageSnapshot,
    source: &crate::ui::plan_quota::PlanLimitSource,
    requests: &[crate::ui::proxy_log::TailRow],
    theme: Theme,
    width: usize,
) -> (Vec<Line<'static>>, Vec<PlanGauge>) {
    usage_rows_with_cpamp(snapshot, source, requests, theme, width, crate::cpamp::shared())
}

fn usage_rows_with_cpamp(
    snapshot: &usage_db::UsageSnapshot,
    source: &crate::ui::plan_quota::PlanLimitSource,
    requests: &[crate::ui::proxy_log::TailRow],
    theme: Theme,
    width: usize,
    cpamp: Option<std::sync::Arc<crate::cpamp::CpampSnapshot>>,
) -> (Vec<Line<'static>>, Vec<PlanGauge>) {
    let (mut rows, gauges) = summary_rows(snapshot, source, cpamp.as_deref(), theme, width);
    while rows.last().is_some_and(|line| line.spans.is_empty()) {
        rows.pop();
    }
    rows.push(heading("Live requests", width, "cli-proxy", theme));
    if let Some(cpamp) = cpamp {
        for request in cpamp.requests.iter() {
            let text = cpamp_request_text(request, &cpamp.prices);
            rows.push(Line::from(Span::styled(kit::clip(&text, width), Style::default().fg(if request.status >= 400 { theme.bad } else { theme.text }))));
        }
    } else {
        for request in requests.iter().rev() {
            rows.push(live_request_line(request, width, theme));
        }
    }
    (rows, gauges)
}

/// The Usage tab's first block: one row per plan window, grouped by provider (a provider label line, a blank
/// spacer row between provider groups), the account, the window, its bar, percent and reset, in the row
/// format Home's ACCOUNTS block uses.
fn accounts_rows(
    source: &crate::ui::plan_quota::PlanLimitSource,
    theme: Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let limits = match source {
        crate::ui::plan_quota::PlanLimitSource::Fixed(limits) if !limits.is_empty() => {
            limits.clone()
        }
        _ => return Vec::new(),
    };
    let ordered = crate::ui::plan_quota::ordered_plan_limits(limits);
    let now = now_ms();
    // The name column (13) and a space (1), the tag (7) and a space (1), the bar and a space (bar + 1), the
    // percent (4), the reset (` ↻` and 15, 17) and a gap (2): 46 cells besides the bar, which takes the rest of
    // the sidebar width.
    let bar_w = width.saturating_sub(46);
    let bar_w = if bar_w < 3 { 0 } else { bar_w };
    let mut rows = vec![heading("ACCOUNTS", width, "window use · ↻ time to reset", theme)];
    for provider in ordered.chunk_by(|a, b| a.provider == b.provider) {
        if rows.len() > 1 {
            rows.push(Line::default());
        }
        rows.push(heading(&provider[0].provider, width, "", theme));
        for limit in provider {
            let label = if limit.account.is_empty() {
                limit.provider.clone()
            } else {
                crate::ui::plan_quota::drawn_account(&limit.account)
            };
            let tag = match limit.window.as_str() {
                "weekly" | "seven_day" | "opencode_weekly" => "wk",
                "opencode_rolling" => "rolling",
                "opencode_monthly" => "monthly",
                other => other,
            };
            let mut spans: Vec<Span<'static>> = vec![
                Span::styled(kit::clip(&label, 13), Style::default().fg(theme.text)),
                Span::raw(" "),
                Span::styled(kit::clip(tag, 7), Style::default().fg(theme.dim)),
                Span::raw(" "),
            ];
            let pct = limit
                .used
                .map(|used| (used.clamp(0.0, 1.0) * 100.0).round() as u32);
            if bar_w > 0 {
                match pct {
                    Some(pct) => {
                        let mut filled = (pct as usize * bar_w + 50) / 100;
                        if pct > 0 && filled == 0 {
                            filled = 1;
                        }
                        let filled = filled.min(bar_w);
                        let colour = if pct >= 85 { theme.bad } else { theme.ok };
                        spans.push(Span::styled("━".repeat(filled), Style::default().fg(colour)));
                        spans.push(Span::styled("╌".repeat(bar_w - filled), Style::default().fg(theme.dim)));
                        spans.push(Span::raw(" "));
                    }
                    None => spans.push(Span::raw(" ".repeat(bar_w + 1))),
                }
            }
            match pct {
                Some(pct) => spans.push(Span::styled(
                    format!("{pct:>3}%"),
                    Style::default().fg(theme.text).add_modifier(Modifier::BOLD),
                )),
                None => spans.push(Span::styled(
                    format!("{:>4}", "n/a"),
                    Style::default().fg(theme.dim),
                )),
            }
            spans.push(Span::styled(
                format!(" ↻{}", kit::clip(&reset_text(limit, now), 15)),
                Style::default().fg(theme.dim),
            ));
            spans.push(Span::raw("  "));
            rows.push(Line::from(spans));
        }
    }
    rows
}

fn cpamp_request_text(request: &crate::cpamp::CpampRequest, prices: &crate::cpamp::CpampPrices) -> String {
    let compact_ms = |value: Option<u64>| value.map_or("-".to_owned(), |ms| if ms < 1000 { format!("{ms}ms") } else { format!("{:.1}s", ms as f64 / 1000.0) });
    let ttft = compact_ms(request.ttft_ms);
    let latency = compact_ms(request.latency_ms);
    let speed = request.tok_per_s().map_or("-".to_owned(), |n| format!("{n:.0}"));
    let cost = request.cost_usd(prices).map_or("no rate".to_owned(), cost_text);
    let time = chrono::DateTime::from_timestamp_millis(request.ts_ms).map(|stamp| stamp.with_timezone(&chrono::Local).format("%H:%M:%S").to_string()).unwrap_or_else(|| "-".to_owned());
    let model = kit::clip(&request.model, 16);
    let account = kit::clip(&format!("{}/{}", request.provider, crate::ui::plan_quota::drawn_account(&request.account)), 20);
    format!("{time}  {model}  {account}  {}  {ttft}  {latency}  {speed}  {}/{}/{}  {cost}", request.status, request.input, request.output, request.cached)
}

/// One cell of a Usage row: the spans drawn together.
type RowCell = Vec<Span<'static>>;

/// The Usage tab's row rule. A row wider than `width` drops its trailing whole cells until the rest
/// fits with an ellipsis, so no cell is cut mid-word; a first cell wider than the row is clipped.
/// `cells` is never empty.
fn fit_cells(cells: Vec<RowCell>, sep: Span<'static>, width: usize) -> Line<'static> {
    let widths: Vec<usize> = cells
        .iter()
        .map(|cell| cell.iter().map(|span| kit::cell_width(&span.content)).sum())
        .collect();
    let row = |kept: usize| widths[..kept].iter().sum::<usize>() + kit::cell_width(&sep.content) * (kept - 1);
    if row(cells.len()) <= width {
        return Line::from(join_cells(&cells, &sep));
    }
    if let Some(kept) = (1..cells.len()).rev().find(|&kept| row(kept) < width) {
        let mut spans = join_cells(&cells[..kept], &sep);
        spans.push(Span::styled("…", sep.style));
        return Line::from(spans);
    }
    let text: String = cells[0].iter().map(|span| span.content.as_ref()).collect();
    let style = cells[0].first().map(|span| span.style).unwrap_or_default();
    Line::from(Span::styled(kit::clip(&text, width), style))
}

fn join_cells(cells: &[RowCell], sep: &Span<'static>) -> Vec<Span<'static>> {
    cells
        .iter()
        .enumerate()
        .flat_map(|(index, cell)| (index > 0).then(|| sep.clone()).into_iter().chain(cell.iter().cloned()))
        .collect()
}

/// One row per daemon forecast row: lane or tree, spent of cap, rate, and runs-out text when known.
/// Empty when the daemon has sent none.
fn forecast_rows(theme: Theme, width: usize) -> Vec<Line<'static>> {
    crate::ui::plan_quota::current_forecast_rows()
        .iter()
        .map(|row| forecast_row(row, theme, width))
        .collect()
}

fn forecast_row(
    row: &crate::ui::plan_quota::ForecastLine,
    theme: Theme,
    width: usize,
) -> Line<'static> {
    let label = format!("  {} {}", row.kind, row.id);
    let amount = format!("${:.2} of ${:.2}", row.spent_usd, row.cap_usd);
    let rate = if row.rate_usd_per_hour > 0.0 {
        format!("+${:.2}/h", row.rate_usd_per_hour)
    } else {
        "no rate".to_owned()
    };
    let mut cells: Vec<RowCell> = vec![
        vec![Span::styled(label, Style::default().fg(theme.text))],
        vec![Span::styled(amount, Style::default().fg(theme.text))],
        vec![Span::styled(rate, Style::default().fg(theme.dim))],
    ];
    if let Some(runs_out) = &row.runs_out {
        cells.push(vec![Span::styled(runs_out.clone(), Style::default().fg(theme.dim))]);
    }
    fit_cells(cells, Span::raw("  "), width)
}

fn live_request_line(
    request: &crate::ui::proxy_log::TailRow,
    width: usize,
    theme: Theme,
) -> Line<'static> {
    let style = Style::default().fg(if request.success { theme.text } else { theme.bad });
    let model = request.model.as_deref().unwrap_or("-");
    let latency = format!("{}ms", (request.latency_secs * 1000.0).round() as u64);
    let status = if request.success { request.status.to_string() } else { format!("{}!", request.status) };
    let cells = [request.time.clone(), String::new(), model.to_owned(), status, latency, "n/a".to_owned()]
        .into_iter()
        .map(|text| vec![Span::styled(text, style)])
        .collect();
    fit_cells(cells, Span::styled(" ", style), width)
}

fn cpamp_summary_rows(
    snapshot: &crate::cpamp::CpampSnapshot,
    source: &crate::ui::plan_quota::PlanLimitSource,
    theme: Theme,
    width: usize,
) -> (Vec<Line<'static>>, Vec<PlanGauge>) {
    let today = &snapshot.today;
    let cost = today.cost_usd.map_or("no rate".to_owned(), cost_text);
    let ok_pct = if today.calls == 0 { 0.0 } else { (today.calls.saturating_sub(today.failed)) as f64 * 100.0 / today.calls as f64 };
    let mut rows = Vec::new();
    let mut gauges = Vec::new();
    rows.push(Line::from(vec![
        Span::styled(cost, Style::default().fg(theme.text).add_modifier(Modifier::BOLD)),
        Span::styled(" today │ ", Style::default().fg(theme.dim)),
        Span::styled(today.calls.to_string(), Style::default().fg(theme.text)),
        Span::styled(" calls │ ", Style::default().fg(theme.dim)),
        Span::styled(format_tokens_u64(today.tokens), Style::default().fg(theme.text)),
        Span::styled(" tok │ ", Style::default().fg(theme.dim)),
        Span::styled(format!("{ok_pct:.1}%"), Style::default().fg(theme.ok)),
        Span::styled(" ok", Style::default().fg(theme.dim)),
    ]));
    rows.push(Line::default());
    let now = snapshot.fetched_ms;
    let fresh = snapshot.quota.iter().filter(|q| q.provider.eq_ignore_ascii_case("claude") && now.saturating_sub(q.observed_at_ms) >= 0 && now.saturating_sub(q.observed_at_ms) < 900_000).collect::<Vec<_>>();
    if fresh.is_empty() {
        let offset = rows.len();
        let (plan_rows, plan_gauges) = plan_limit_rows(source, theme, width);
        for mut g in plan_gauges {
            g.row += offset;
            gauges.push(g);
        }
        rows.extend(plan_rows);
    } else {
        rows.push(heading("Plan limits", width, "quota snapshots", theme));
        for q in fresh {
            rows.push(Line::from(Span::styled(format!("{} {} {:.0}% · {}s ago", crate::ui::plan_quota::drawn_account(&q.account), q.window, q.used_percent, now.saturating_sub(q.observed_at_ms) / 1000), Style::default().fg(theme.text))));
        }
    }
    rows.extend(forecast_rows(theme, width));
    rows.push(Line::default());
    rows.push(heading("Spend by provider", width, "cost today", theme));
    let mut providers = std::collections::BTreeMap::<String, f64>::new();
    for request in &snapshot.requests {
        if let Some(cost) = request.cost_usd(&snapshot.prices) {
            let provider = request.model.split_once('/').map_or("-", |(provider, _)| provider);
            *providers.entry(provider.to_owned()).or_default() += cost;
        }
    }
    if providers.is_empty() {
        rows.push(Line::from(Span::styled("no rate", Style::default().fg(theme.dim))));
    } else {
        for (provider, cost) in providers {
            rows.push(Line::from(Span::styled(format!("{provider:<14} {}", cost_text(cost)), Style::default().fg(theme.text))));
        }
    }
    rows.push(Line::default());
    rows.extend(day_spend_rows(usage_db::day().as_deref(), theme, width));
    (rows, gauges)
}
