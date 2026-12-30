//! The Usage tab's summary and plan-limit rows, with the run-out time each plan limit is heading
//! for: the row text the feed fills in `PlanLimit.runs_out`, and the soonest run-out in the summary.
//! Its money is the published day's (`usage_db::day`): paid dollars, with account use apart from them.

use std::cmp::Reverse;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::ui::kit;
use crate::ui::plan_quota::{drawn_account, flat_account_name};
use crate::panel_data::usage_db::{self, DayUsage};
use crate::account_mask::mask_account_email;

use super::{
    PlanGauge, RowCell, Theme, cost_text, cpamp_summary_rows, fit_cells, format_tokens_u64, heading,
    number, row_model_tokens, text,
};
use crate::ui::tabs::usage_balance::human_reset;
use crate::ui::tabs::usage_pie::{row_failed, unbilled_failure};

const PLAN_LABEL_WIDTH: usize = 8;
const PLAN_RESET_WIDTH: usize = 17;
/// Fixed cells around the bar: indent, label, gaps, percent, reset.
const PLAN_ROW_FIXED: usize = 2 + PLAN_LABEL_WIDTH + 2 + 4 + 1 + 1 + PLAN_RESET_WIDTH;

/// One bar width for every plan-limit row at this panel width.
fn plan_bar_width(width: usize) -> usize {
    width.saturating_sub(PLAN_ROW_FIXED).max(1)
}

pub(super) fn plan_limit_rows(
    source: &crate::ui::plan_quota::PlanLimitSource,
    theme: Theme,
    width: usize,
) -> (Vec<Line<'static>>, Vec<PlanGauge>) {
    let mut rows = Vec::new();
    let mut gauges = Vec::new();
    let plan_result = match source {
        crate::ui::plan_quota::PlanLimitSource::Fixed(limits) => Ok(limits.clone()),
        crate::ui::plan_quota::PlanLimitSource::None => Err("no plan-limit client".to_owned()),
    };
    match plan_result {
        Ok(limits) if !limits.is_empty() => {
            let ordered = crate::ui::plan_quota::ordered_plan_limits(limits);
            let bar_width = plan_bar_width(width);
            let mut current_provider: Option<String> = None;
            let mut current_account: Option<(String, String)> = None;
            let mut account_has_window = false;
            let mut account_line_pushed = false;
            let mut account_text_windows = Vec::new();
            for limit in ordered {
                let account = (limit.provider.clone(), limit.account.clone());
                if current_account.as_ref() != Some(&account) {
                    if let Some((_, previous_account)) = current_account.take()
                        && (!account_has_window || !account_text_windows.is_empty()) {
                            let message = if account_has_window {
                                format!("  {}", account_text_windows.join(" · "))
                            } else if account_text_windows.is_empty() {
                                format!("  {} · no usage data", drawn_account(&previous_account))
                            } else {
                                format!("  {}  {}", drawn_account(&previous_account), account_text_windows.join(" · "))
                            };
                            rows.push(Line::from(Span::styled(message, Style::default().fg(theme.dim))));
                        }
                    account_text_windows.clear();
                    if current_provider.as_deref() != Some(limit.provider.as_str()) {
                        current_provider = Some(limit.provider.clone());
                        rows.push(heading("Plan limits", width, &limit.provider, theme));
                    }
                    current_account = Some(account);
                    account_has_window = false;
                    account_line_pushed = false;
                }
                if let Some(used) = limit.used {
                    account_has_window = true;
                    if !account_line_pushed {
                        let (_, account) = current_account.as_ref().expect("current account");
                        rows.push(Line::from(Span::styled(
                            format!("  {}", drawn_account(account)),
                            Style::default().fg(theme.text),
                        )));
                        account_line_pushed = true;
                    }
                    let reset = human_reset(limit.resets_at.as_deref())
                        .map(|text| kit::clip(&text, PLAN_RESET_WIDTH));
                    let runs_out = limit.runs_out.as_deref();
                    let api = limit.api_usd.map(|usd| format!("{} api", cost_text(usd)));
                    let reset_tail = reset.as_ref().map_or(0, |text| 1 + kit::cell_width(text));
                    let runs_out_tail = runs_out.map_or(0, |text| 1 + kit::cell_width(text));
                    let api_tail = api.as_ref().map_or(0, |text| 1 + kit::cell_width(text));
                    let row_bar_width = bar_width
                        .saturating_sub(
                            (reset_tail + runs_out_tail + api_tail).saturating_sub(PLAN_RESET_WIDTH + 1),
                        )
                        .max(1);
                    let label = format!("  {:>w$}  ", kit::clip(&limit.window, PLAN_LABEL_WIDTH).trim_end(), w = PLAN_LABEL_WIDTH);
                    let percentage = format!("{:>3.0}%", used * 100.0);
                    let x = (kit::cell_width(&label) + kit::cell_width(&percentage) + 1) as u16;
                    gauges.push(PlanGauge {
                        row: rows.len(),
                        x,
                        width: row_bar_width as u16,
                        ratio: used.clamp(0.0, 1.0),
                        style: kit::heat(used),
                    });
                    let mut cells: Vec<RowCell> = vec![
                        vec![
                            Span::styled(label, Style::default().fg(theme.text)),
                            Span::styled(percentage, kit::heat(used)),
                        ],
                        vec![Span::raw(" ".repeat(row_bar_width))],
                    ];
                    if let Some(text) = reset {
                        cells.push(vec![Span::styled(text, Style::default().fg(theme.dim))]);
                    }
                    if let Some(text) = runs_out {
                        cells.push(vec![Span::styled(text.to_owned(), Style::default().fg(theme.dim))]);
                    }
                    if let Some(text) = api {
                        cells.push(vec![Span::styled(text, Style::default().fg(theme.dim))]);
                    }
                    rows.push(fit_cells(cells, Span::raw(" "), width));
                } else if limit.window != "n/a" {
                    account_text_windows.push(limit.window);
                }
            }
            if let Some((_, account)) = current_account
                && !account_has_window {
                    let message = if account_text_windows.is_empty() {
                        format!("  {} · no usage data", drawn_account(&account))
                    } else {
                        format!("  {}  {}", drawn_account(&account), account_text_windows.join(" · "))
                    };
                    rows.push(Line::from(Span::styled(message, Style::default().fg(theme.dim))));
                }
            if account_has_window && !account_text_windows.is_empty() {
                rows.push(Line::from(Span::styled(
                    format!("  {}", account_text_windows.join(" · ")),
                    Style::default().fg(theme.dim),
                )));
            }
        }
        Ok(_) => {
            rows.push(heading("Plan limits", width, "", theme));
            rows.push(Line::from(Span::styled(
                crate::ui::plan_quota::unavailable_line("no plan limits found"),
                Style::default().fg(theme.dim),
            )));
        }
        Err(reason) => {
            rows.push(heading("Plan limits", width, "", theme));
            rows.push(Line::from(Span::styled(
                crate::ui::plan_quota::unavailable_line(&reason),
                Style::default().fg(theme.dim),
            )));
        }
    }
    rows.extend(crate::ui::tabs::usage_balance::balance_rows(&crate::ui::plan_quota::current_balances(), theme, width));
    (rows, gauges)
}

pub(super) fn summary_rows(
    snapshot: &usage_db::UsageSnapshot,
    source: &crate::ui::plan_quota::PlanLimitSource,
    cpamp: Option<&crate::cpamp::CpampSnapshot>,
    theme: Theme,
    width: usize,
) -> (Vec<Line<'static>>, Vec<PlanGauge>) {
    if let Some(cpamp) = cpamp {
        return cpamp_summary_rows(cpamp, source, theme, width);
    }
    let mut rows = Vec::new();
    let mut gauges = Vec::new();
    if !snapshot.loaded {
        rows.push(Line::from(Span::styled("Loading usage totals…", Style::default().fg(theme.dim))));
        return (rows, gauges);
    }

    let requests = &snapshot.dump.requests;
    let calls = requests.len();

    let mut ok_calls: usize = 0;
    let mut any_summed = false;
    let mut input_tokens = Some(0u64);
    let mut output_tokens = Some(0u64);
    let mut cached_tokens = Some(0u64);

    for row in requests {
        if !row_failed(row) {
            ok_calls += 1;
        }
        if unbilled_failure(row) {
            continue;
        }
        any_summed = true;

        let in_tok = number(row, &["input_tokens", "inputTokens", "prompt_tokens"]);
        let out_tok = number(row, &["output_tokens", "outputTokens", "completion_tokens"]);
        let cache_tok = number(row, &["cached_tokens"]);

        input_tokens = input_tokens.and_then(|tot| in_tok.map(|v| tot.saturating_add(v)));
        output_tokens = output_tokens.and_then(|tot| out_tok.map(|v| tot.saturating_add(v)));
        cached_tokens = cached_tokens.and_then(|tot| cache_tok.map(|v| tot.saturating_add(v)));
    }

    // Only unbilled failures: the totals are unknown, not zero.
    if calls > 0 && !any_summed {
        (input_tokens, output_tokens, cached_tokens) = (None, None, None);
    }

    let day = usage_db::day();
    let dim = Style::default().fg(theme.dim);
    // The day covers every session, the totals row under it this chat alone, so the two stay on rows of their own.
    if let Some(day) = day.as_deref().filter(|day| !day.models.is_empty()) {
        let paid: f64 = day.models.iter().map(|model| model.paid_cost_nano_usd).sum();
        rows.push(fit_cells(
            vec![
                vec![
                    Span::styled(money(paid), Style::default().fg(theme.text).add_modifier(Modifier::BOLD)),
                    Span::styled(" paid", dim),
                ],
                vec![Span::styled("last 24h, all sessions", dim)],
            ],
            Span::styled(" · ", dim),
            width,
        ));
    }

    // Today totals line matching demo today_line style:
    // (N calls today | tokens tok | P% ok)
    let calls_str = if calls >= 1_000 {
        format!("{:.1}k", calls as f64 / 1000.0)
    } else {
        calls.to_string()
    };

    let total_tokens_str = match (input_tokens, output_tokens, cached_tokens) {
        (Some(i), Some(o), Some(c)) => format_tokens_u64(i + o + c),
        _ => "n/a".to_owned(),
    };

    let ok_percent_str = if calls > 0 {
        format!("{:.1}%", (ok_calls as f64 / calls as f64) * 100.0)
    } else {
        "n/a".to_owned()
    };

    rows.push(fit_cells(
        vec![
            vec![Span::styled(calls_str, Style::default().fg(theme.text)), Span::styled(" calls today", dim)],
            vec![Span::styled(total_tokens_str, Style::default().fg(theme.text)), Span::styled(" tok", dim)],
            vec![Span::styled(ok_percent_str, Style::default().fg(theme.ok)), Span::styled(" ok", dim)],
        ],
        Span::styled("  │  ", dim),
        width,
    ));
    let soonest = match source {
        crate::ui::plan_quota::PlanLimitSource::Fixed(limits) => limits
            .iter()
            .filter(|limit| limit.runs_out_ms.is_some())
            .min_by_key(|limit| limit.runs_out_ms),
        crate::ui::plan_quota::PlanLimitSource::None => None,
    };
    if let Some(limit) = soonest
        && let Some(runs_out) = limit.runs_out.as_deref()
    {
        rows.push(fit_cells(
            vec![
                vec![Span::styled("runs out soonest", dim)],
                vec![Span::styled(drawn_account(&limit.account), Style::default().fg(theme.text))],
                vec![Span::styled(runs_out.to_owned(), Style::default().fg(theme.text))],
            ],
            Span::styled(" ", dim),
            width,
        ));
    }
    rows.push(Line::default());

    // Heading: Plan limits
    let offset = rows.len();
    let (plan_rows, plan_gauges) = plan_limit_rows(source, theme, width);
    for mut g in plan_gauges {
        g.row += offset;
        gauges.push(g);
    }
    rows.extend(plan_rows);
    rows.extend(super::forecast_rows(theme, width));
    rows.push(Line::default());

    rows.extend(day_spend_rows(day.as_deref(), theme, width));
    let raw_keys: std::collections::BTreeSet<&str> = requests
        .iter()
        .filter(|row| !unbilled_failure(row))
        .filter_map(|row| text(row, &["account", "account_email", "email"]))
        .collect();
    // A bucket is keyed by the account's identity, never by the text it draws: a shown name can equal
    // another bucket's text, and the two must stay apart. The key is (is a provider fallback, identity).
    let mut account_stats =
        std::collections::BTreeMap::<(bool, String), (String, u64, bool)>::new();
    for row in requests.iter().filter(|row| !unbilled_failure(row)) {
        let model = text(row, &["model"]).unwrap_or("unknown");
        let provider = model.split_once('/').map_or(model, |(provider, _)| provider);
        let raw = text(row, &["account", "account_email", "email"]).unwrap_or("");
        let (key, shown) = if raw.contains('@') {
            ((false, mask_account_email(raw).into_owned()), drawn_account(raw))
        } else if let Some(name) = flat_account_name(raw, &raw_keys) {
            ((false, raw.to_owned()), name)
        } else {
            ((true, provider.to_owned()), provider.to_owned())
        };
        let entry = account_stats.entry(key).or_insert((shown, 0u64, true));
        match row_model_tokens(row) {
            Some(tokens) => entry.1 = entry.1.saturating_add(tokens),
            None => entry.2 = false,
        }
    }
    // No records, no block: the heading goes with its rows, as in the spend tables.
    if !account_stats.is_empty() {
        rows.push(heading("By account", width, "tokens", theme));
        let mut stats: Vec<_> = account_stats.into_values().collect();
        stats.sort_by(|a, b| a.0.cmp(&b.0));
        for (account, tokens, tok_complete) in &stats {
            let tok_str = if *tok_complete { format_tokens_u64(*tokens) } else { "n/a".to_owned() };
            rows.push(Line::from(Span::styled(
                format!("{account:<16} {tok_str:>8}"),
                Style::default().fg(theme.text),
            )));
        }
    }
    let input_label = input_tokens.map_or_else(|| "n/a".to_owned(), |n| n.to_string());
    let output_label = output_tokens.map_or_else(|| "n/a".to_owned(), |n| n.to_string());
    let cached_label = cached_tokens.map_or_else(|| "n/a".to_owned(), |n| n.to_string());
    let total_label = input_tokens
        .zip(output_tokens)
        .zip(cached_tokens)
        .map(|((i, o), c)| (i + c + o).to_string())
        .unwrap_or_else(|| "n/a".to_owned());
    rows.push(Line::from(Span::styled(
        format!("{input_label} input tokens  │  {output_label} output tokens  │  {cached_label} cached tokens  │  {total_label} total tokens"),
        Style::default().fg(theme.dim),
    )));
    let mut failures = std::collections::BTreeMap::<u64, usize>::new();
    let mut failed_count = 0usize;
    for row in requests {
        let failure_status = number(row, &["failure_status"]);
        let legacy_status = number(row, &["status", "status_code", "statusCode"]);
        let legacy_failure = legacy_status.is_some_and(|status| !(200..300).contains(&status));
        let failed = row.fields.get("failed").and_then(Value::as_bool) == Some(true)
            || failure_status.is_some_and(|status| status != 0)
            || legacy_failure;
        if failed {
            failed_count += 1;
            let status = failure_status
                .filter(|status| *status != 0)
                .or_else(|| legacy_status.filter(|status| !(200..300).contains(status)))
                .unwrap_or(1);
            *failures.entry(status).or_default() += 1;
        }
    }
    rows.push(Line::from(Span::styled(
        format!("{failed_count} failed"),
        Style::default().fg(if failed_count == 0 { theme.ok } else { theme.bad }),
    )));
    if !failures.is_empty() {
        let failure_text = failures
            .iter()
            .map(|(status, count)| format!("{status}: {count}"))
            .collect::<Vec<_>>()
            .join(" · ");
        rows.push(Line::from(Span::styled(failure_text, Style::default().fg(theme.bad))));
    }
    let mut ttfts: Vec<u64> = requests.iter().filter_map(|row| number(row, &["ttft_ms"])).collect();
    ttfts.sort_unstable();
    if let (Some(p50), Some(max)) = (crate::ui::tabs::proxy::percentile(&ttfts, 0.5), ttfts.last()) {
        rows.push(Line::from(Span::styled(
            format!("ttft p50 {p50}ms · max {max}ms"),
            Style::default().fg(theme.dim),
        )));
    }

    (rows, gauges)
}

/// The width the spend tables show INPUT, OUTPUT and LIST and their legend from, as the redesign's SPEND blocks do.
const SPEND_WIDE: usize = 99;
/// The cells of a spend row's share: `100%` after a space.
const SHARE_W: usize = 5;

/// One row of a spend table: what a model or a seat used in the published day. `paid` is the money paid per use and
/// `list` the account calls at list price, both in dollars; list is never added to paid. `account` is the account use
/// text, `-` when the row has no account call.
struct Spend<'a> {
    key: &'a str,
    calls: u64,
    input: Option<u64>,
    output: Option<u64>,
    failed: u64,
    paid: f64,
    list: f64,
    account: String,
}

/// The published day's spend tables and a blank row under them: By model, then Who spent in the grouping `v` chose. A
/// table with no rows is left out with its heading, so an empty or unpublished day draws nothing.
pub(super) fn day_spend_rows(day: Option<&DayUsage>, theme: Theme, width: usize) -> Vec<Line<'static>> {
    let Some(day) = day else {
        return Vec::new();
    };
    let (by, who) = match super::spend_view() {
        super::SpendView::Seat => ("by seat · ", seat_spend(day)),
        super::SpendView::Model => ("by model · ", model_spend(day)),
    };
    let tables = [
        spend_table("By model", "", model_spend(day), theme, width),
        spend_table("Who spent", by, who, theme, width),
    ];
    let mut rows = Vec::new();
    for table in tables.into_iter().filter(|table| !table.is_empty()) {
        if !rows.is_empty() {
            rows.push(Line::default());
        }
        rows.extend(table);
    }
    if rows.is_empty() {
        return rows;
    }
    if width >= SPEND_WIDE {
        rows.push(Line::from(Span::styled(
            "PAID money paid per use · LIST what account use would cost at list price, not added to paid",
            Style::default().fg(theme.dim),
        )));
    }
    rows.push(Line::default());
    rows
}

fn model_spend(day: &DayUsage) -> Vec<Spend<'_>> {
    day.models
        .iter()
        .map(|model| Spend {
            key: &model.model,
            calls: model.calls,
            input: model.input,
            output: model.output,
            failed: model.failed,
            paid: model.paid_cost_nano_usd,
            list: model.list_cost_nano_usd,
            account: account_text(&model.account_use, model.account_tokens),
        })
        .collect()
}

/// The day's seats; none while they have not been read yet.
fn seat_spend(day: &DayUsage) -> Vec<Spend<'_>> {
    day.seats
        .iter()
        .flatten()
        .map(|seat| Spend {
            key: &seat.seat,
            calls: seat.calls,
            input: seat.input,
            output: seat.output,
            failed: seat.failed,
            paid: seat.paid_cost_nano_usd,
            list: seat.list_cost_nano_usd,
            account: account_text(&seat.account_use, seat.account_tokens),
        })
        .collect()
}

/// The ACCOUNT cell: the account use text, else the account tokens, `-` when there is neither.
fn account_text(text: &str, tokens: u64) -> String {
    if !text.is_empty() {
        text.to_owned()
    } else if tokens > 0 {
        format!("{} tok", format_tokens_u64(tokens))
    } else {
        "-".to_owned()
    }
}

/// A dollar amount of the day, as the redesign's SPEND blocks write it.
fn money(usd: f64) -> String {
    format!("${usd:.2}")
}

/// A number column of a spend table: its head, its style, its cells and its width, one space before it included.
struct SpendColumn {
    head: &'static str,
    style: Style,
    cells: Vec<String>,
    width: usize,
}

fn spend_column(
    rows: &[Spend<'_>],
    head: &'static str,
    style: Style,
    text: impl Fn(&Spend<'_>) -> String,
) -> SpendColumn {
    let cells: Vec<String> = rows.iter().map(text).collect();
    let width = 1 + cells.iter().map(|cell| kit::cell_width(cell)).fold(head.len(), usize::max);
    SpendColumn { head, style, cells, width }
}

/// One spend table, most input first, in the columns of the redesign's SPEND block: KEY, CALLS, FAIL, PAID, ACCOUNT (cut
/// to `ACCOUNT_MAX`), then a bar of the row's input against the largest and its share of the total; INPUT, OUTPUT and
/// LIST from `SPEND_WIDE`. The key takes the cut down to `KEY_FLOOR`; under that the row drops its last cells
/// (`fit_cells`). `by` opens the heading's right text. No rows, no table.
fn spend_table(
    title: &str,
    by: &str,
    mut rows: Vec<Spend<'_>>,
    theme: Theme,
    width: usize,
) -> Vec<Line<'static>> {
    const ACCOUNT_HEAD: &str = "ACCOUNT";
    const ACCOUNT_MAX: usize = 22;
    const BAR_HEADS: [&str; 2] = ["INPUT, AGAINST THE LARGEST · SHARE", "VS LARGEST · SHARE"];
    const KEY_MIN: usize = 16;
    const KEY_FLOOR: usize = 12;
    if rows.is_empty() {
        return Vec::new();
    }
    let dim = Style::default().fg(theme.dim);
    let body = Style::default().fg(theme.text);
    let bad = Style::default().fg(theme.bad).add_modifier(Modifier::BOLD);
    let count = |value: Option<u64>| value.map_or_else(|| "-".to_owned(), format_tokens_u64);
    rows.sort_by_key(|spend| Reverse(spend.input.unwrap_or(0)));
    let total = rows.iter().filter_map(|spend| spend.input).reduce(|a, b| a + b);
    let largest = rows.iter().filter_map(|spend| spend.input).max().unwrap_or(0);

    let wide = width >= SPEND_WIDE;
    let mut columns = vec![spend_column(&rows, "CALLS", body, |spend| spend.calls.to_string())];
    if wide {
        columns.push(spend_column(&rows, "INPUT", body, |spend| count(spend.input)));
        columns.push(spend_column(&rows, "OUTPUT", body, |spend| count(spend.output)));
    }
    columns.push(spend_column(&rows, "FAIL", bad, |spend| {
        if spend.failed > 0 { format!("✗{}", spend.failed) } else { String::new() }
    }));
    columns.push(spend_column(&rows, "PAID", body, |spend| money(spend.paid)));
    if wide {
        columns.push(spend_column(&rows, "LIST", body, |spend| money(spend.list)));
    }

    let numbers: usize = columns.iter().map(|column| column.width).sum();
    let account_w = rows
        .iter()
        .map(|spend| kit::cell_width(&spend.account))
        .fold(ACCOUNT_HEAD.len(), usize::max)
        .min(ACCOUNT_MAX);
    let longest = rows.iter().map(|spend| kit::cell_width(spend.key)).max().unwrap_or(0);
    // What the key and the bar's head share: the row less the number columns, the account column and the two gaps.
    let room = width.saturating_sub(numbers + account_w + 4);
    let bar_head = BAR_HEADS.into_iter().find(|head| kit::cell_width(head) + KEY_MIN <= room);
    let key_max = room.saturating_sub(bar_head.map_or(SHARE_W, |head| kit::cell_width(head)));
    let key_w = (longest + 1).max(KEY_MIN).min(key_max.max(KEY_FLOOR));
    let bar_w = bar_head.map_or(0, |_| room.saturating_sub(key_w + SHARE_W));

    let input = format!("{} input", count(total));
    let right = [format!("{by}last 24h · {input}"), format!("{by}{input}")]
        .into_iter()
        .find(|right| kit::cell_width(title) + 3 + kit::cell_width(right) <= width)
        .unwrap_or(input);
    let mut head: Vec<RowCell> = vec![vec![Span::styled(kit::clip("KEY", key_w), dim)]];
    head.extend(columns.iter().map(|column| vec![Span::styled(format!("{:>w$}", column.head, w = column.width), dim)]));
    head.push(vec![Span::styled(format!("  {}", kit::clip(ACCOUNT_HEAD, account_w)), dim)]);
    head.push(vec![Span::styled(format!("  {}", bar_head.unwrap_or("SHARE")), dim)]);
    let mut lines = vec![heading(title, width, &right, theme), fit_cells(head, Span::styled("", dim), width)];

    for (index, spend) in rows.iter().enumerate() {
        let mut cells: Vec<RowCell> = vec![vec![Span::styled(kit::clip(spend.key, key_w), body)]];
        cells.extend(columns.iter().map(|column| {
            vec![Span::styled(format!("{:>w$}", column.cells[index], w = column.width), column.style)]
        }));
        cells.push(vec![Span::styled(format!("  {}", kit::clip(&spend.account, account_w)), dim)]);
        let fraction = match spend.input {
            Some(input) if largest > 0 => input as f64 / largest as f64,
            _ => 0.0,
        };
        let share = match (spend.input, total) {
            (Some(input), Some(total)) if total > 0 => format!(" {:>3}%", input * 100 / total),
            _ => format!(" {:>3} ", "-"),
        };
        let mut bar: RowCell = vec![Span::raw("  ")];
        bar.extend(kit::bar(fraction, bar_w, &kit::HEAT).spans);
        bar.push(Span::styled(share, dim));
        cells.push(bar);
        lines.push(fit_cells(cells, Span::styled("", dim), width));
    }
    lines
}
