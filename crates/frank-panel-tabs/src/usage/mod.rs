//! The Usage tab: the session's calls in the window, the spend by seat, by provider, by model and
//! by account, the model share pie, and the latest requests.
//!
//! Source: old Frank `crates/frank_chat/src/ui/tabs/usage.rs` (totals line, spend by provider, by
//! model and who spent; its request line puts the clock, then the figures, then the names). The
//! pie is `pie.rs`, from `crates/frank_chat/src/ui/tabs/usage_pie.rs`.

use std::collections::BTreeMap;

use frank_archive::usage::mask_account;
use frank_fmt::token_format::TokenFormat;
use frank_panel_wire::{TokenTally, TokenUsage, UsageTally};
use frank_settings::panel::PanelTab;
use frank_tui_chat::chat::PanelLook;
use frank_tui_chat::chat::look::FooterLook;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::{
    Cow, PanelRow, TabDef, TabSource, Title, Tone, cost, count, empty_rows, heading, local_clock,
    panel_rows, tone_colour,
};
use crate::models::roles_edit_table;

mod pie;
mod tokens;

use tokens::token_rows;

/// The pie block's size. A braille cell is two dots wide and four tall, and a terminal cell is
/// about twice as tall as wide, so twice the rows in columns draws a round pie with no blank
/// columns around it.
const PIE_ROWS: usize = 6;
const PIE_COLS: usize = PIE_ROWS * 2;

pub const TAB: TabDef = TabDef {
    id: Cow::Borrowed(PanelTab::Usage.id()),
    title: Title::Themed(title),
    rows,
};

fn title(look: &PanelLook) -> String {
    look.theme.panel_tab_usage.clone()
}

fn rows(source: &TabSource<'_>) -> Vec<Line<'static>> {
    let look = source.look;
    let tokens = &source.tokens;
    let footer = source.footer;
    let Some(usage) = &source.document.usage else {
        return empty_rows(look, &look.theme.panel_empty);
    };
    let mut rows = vec![
        heading(
            look,
            &format!("{} {}d", look.theme.panel_label_window, usage.window_days),
        ),
        Line::styled(
            look.theme.panel_usage_window_hint.clone(),
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        ),
    ];
    rows.extend(panel_rows(
        look,
        vec![
            PanelRow::new(
                &look.theme.panel_label_requests,
                usage.totals.requests.to_string(),
            ),
            PanelRow::new(
                &look.theme.panel_label_tokens,
                count(usage.totals.total_tokens, tokens),
            ),
            PanelRow::new(
                &look.theme.panel_label_cost,
                cost(usage.totals.cost_nano_usd, footer),
            ),
        ],
    ));
    if let Some(token_usage) = &source.document.token_usage {
        rows.push(Line::default());
        rows.extend(token_rows(look, tokens, footer, token_usage));
        let spend = spend_rows(look, tokens, token_usage, usize::from(source.width));
        if !spend.is_empty() {
            rows.push(Line::default());
            rows.extend(spend);
        }
    }
    rows.push(Line::default());
    rows.push(heading(look, &look.theme.panel_label_provider));
    rows.extend(tally_rows(
        look,
        tokens,
        footer,
        &usage.by_provider,
        None,
        false,
    ));
    rows.push(Line::default());
    rows.push(heading(look, &look.theme.panel_label_model));
    rows.extend(tally_rows(
        look,
        tokens,
        footer,
        &usage.by_model,
        None,
        true,
    ));
    let slices = shares(&usage.by_model);
    let pie = pie::share_pie(&slices, PIE_COLS, PIE_ROWS, &look.theme.panel_pie_colours);
    if !pie.is_empty() {
        rows.push(Line::default());
        rows.push(heading(look, &look.theme.panel_label_share));
        rows.extend(pie);
    }
    rows.push(Line::default());
    rows.push(heading(look, &look.theme.panel_label_account));
    rows.extend(tally_rows(
        look,
        tokens,
        footer,
        &usage.by_account,
        Some(&usage.account_names),
        false,
    ));
    if usage.requests.iter().any(|request| !request.ok) {
        rows.push(Line::default());
        rows.push(Line::styled(
            "FAILED REQUESTS",
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        ));
        rows.extend(failed_rows(source, usage));
    }
    if !usage.requests.is_empty() {
        rows.push(Line::default());
        rows.push(heading(look, &look.theme.panel_label_recent));
        rows.extend(request_rows(source, usage));
    }
    rows
}

/// One row per failed request, its reason in the Fail tone and the account that served it; a
/// request with no recorded reason shows `failed`.
fn failed_rows(source: &TabSource<'_>, usage: &frank_panel_wire::UsageInfo) -> Vec<Line<'static>> {
    let look = source.look;
    let table = usage
        .requests
        .iter()
        .filter(|request| !request.ok)
        .map(
            |request| match (&request.reason, request.account.as_deref()) {
                (Some(reason), Some(account)) => PanelRow::new(
                    reason.clone(),
                    format!(
                        "on {}",
                        account_name(account, &usage.account_names, |key| {
                            usage.by_account.iter().any(|tally| tally.key == key)
                        })
                    ),
                )
                .tone(Some(Tone::Fail)),
                (Some(reason), None) => PanelRow::new(reason.clone(), "").tone(Some(Tone::Fail)),
                (None, _) => PanelRow::new("failed", "").tone(Some(Tone::Fail)),
            },
        )
        .collect();
    panel_rows(look, table)
}

/// The newest `panelUsageRequestRows` requests, oldest first, behind one row counting the rest.
fn request_rows(source: &TabSource<'_>, usage: &frank_panel_wire::UsageInfo) -> Vec<Line<'static>> {
    let look = source.look;
    let tokens = &source.tokens;
    let footer = source.footer;
    let hidden = match look.theme.panel_usage_request_rows {
        0 => 0,
        cap => usage.requests.len().saturating_sub(cap),
    };
    let mut lines = Vec::new();
    if hidden > 0 {
        lines.push(Line::styled(
            look.theme
                .panel_requests_more
                .replace("{count}", &hidden.to_string()),
            Style::default().fg(Color::Indexed(look.theme.panel_tab_dim)),
        ));
    }
    let table = usage.requests[hidden..]
        .iter()
        .map(|request| {
            let account = request
                .account
                .as_deref()
                .map(|label| {
                    account_name(label, &usage.account_names, |key| {
                        usage.by_account.iter().any(|tally| tally.key == key)
                    })
                })
                .unwrap_or_else(|| "-".to_owned());
            let clock = local_clock(request.at_ms);
            let label = if request.ok {
                clock
            } else {
                format!("{clock} {}", source.texts.fail_glyph)
            };
            let value = format!(
                "{} · {}/{} tok · {account} · {}/{}",
                cost(request.cost_nano_usd, footer),
                count(request.input, tokens),
                count(request.output, tokens),
                request.provider,
                request.model
            );
            PanelRow::new(label, value).tone((!request.ok).then_some(Tone::Fail))
        })
        .collect();
    lines.extend(panel_rows(look, table));
    lines
}

/// The name an account draws as: its shown name from `account_names` when it has one, else its label
/// masked. A shown name that equals another account's label on screen draws `name (label)`, so two
/// accounts on one screen never read alike. `on_screen` says whether a label is on the screen.
pub(crate) fn account_name(
    label: &str,
    names: &BTreeMap<String, String>,
    on_screen: impl Fn(&str) -> bool,
) -> String {
    let Some(name) = names.get(label) else {
        return mask_account(label);
    };
    if on_screen(name) {
        format!("{name} ({})", mask_account(label))
    } else {
        name.clone()
    }
}

/// One row per tally: the request count, then the figures, then the key last, so a narrow panel
/// clips the key and keeps the figures. `accounts` holds the shown names of a by-account table, which
/// draws each key as its account's name (masked when it has none). A `coloured` table draws each key
/// in its pie slice's colour.
fn tally_rows(
    look: &PanelLook,
    tokens: &TokenFormat<'_>,
    footer: &FooterLook,
    tallies: &[UsageTally],
    accounts: Option<&BTreeMap<String, String>>,
    coloured: bool,
) -> Vec<Line<'static>> {
    let table = tallies
        .iter()
        .map(|tally| {
            PanelRow::new(
                tally.requests.to_string(),
                format!(
                    "{} tok · {}",
                    count(tally.total_tokens, tokens),
                    cost(tally.cost_nano_usd, footer)
                ),
            )
        })
        .collect();
    panel_rows(look, table)
        .into_iter()
        .zip(tallies)
        .enumerate()
        .map(|(slice, (mut line, tally))| {
            let key = match accounts {
                Some(names) => account_name(&tally.key, names, |key| {
                    tallies.iter().any(|other| other.key == key)
                }),
                None => tally.key.clone(),
            };
            let pies = &look.theme.panel_pie_colours;
            let colour = match pies.get(slice % pies.len().max(1)) {
                Some(colour) if coloured => *colour,
                _ => look.theme.panel_value,
            };
            line.spans.push(Span::styled(
                format!(" · {key}"),
                Style::default().fg(Color::Indexed(colour)),
            ));
            line
        })
        .collect()
}

/// The SPEND table by seat: one row per seat, keyed by seat name, giving its calls, input and
/// output tokens, its failures and its share of the window's input as a bar and a percent. Rows
/// run in descending input, as the mock's do. Empty when the window has no seat row.
fn spend_rows(
    look: &PanelLook,
    tokens: &TokenFormat<'_>,
    token_usage: &TokenUsage,
    width: usize,
) -> Vec<Line<'static>> {
    if token_usage.by_seat.is_empty() {
        return Vec::new();
    }
    let mut seats: Vec<&TokenTally> = token_usage.by_seat.iter().collect();
    seats.sort_by(|a, b| b.input.cmp(&a.input).then_with(|| a.key.cmp(&b.key)));
    let total: u64 = seats.iter().map(|tally| tally.input).sum();
    let (key_cells, bar_cells) = spend_columns(width);
    let window = if token_usage.window_days == 1 {
        "today".to_owned()
    } else {
        format!("{}d", token_usage.window_days)
    };
    let summary = format!("by seat · {window} · {} input", count(Some(total), tokens));
    let mut rows = vec![spend_heading(look, &summary, width)];
    let faint = Style::default().fg(Color::Indexed(look.theme.panel_tab_dim));
    rows.push(Line::styled(
        format!(
            "{}{}{}{}{}  SHARE",
            roles_edit_table::cell("KEY", key_cells),
            roles_edit_table::number("CALLS", 6),
            roles_edit_table::number("INPUT", 8),
            roles_edit_table::number("OUTPUT", 8),
            roles_edit_table::number("FAIL", 6),
        ),
        faint,
    ));
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let value = Style::default().fg(Color::Indexed(look.theme.panel_value));
    let label = Style::default().fg(Color::Indexed(look.theme.panel_label));
    let fail = Style::default()
        .fg(Color::Indexed(tone_colour(look, Tone::Fail)))
        .add_modifier(Modifier::BOLD);
    for tally in seats {
        let share = if total == 0 {
            0
        } else {
            (tally.input.saturating_mul(100) / total) as usize
        };
        let failures = tally
            .ok_calls
            .map_or(0, |ok| tally.calls.saturating_sub(ok));
        let fail_text = if failures > 0 {
            format!("{}{failures}", look.theme.fail_glyph)
        } else {
            String::new()
        };
        let mut spans = vec![
            Span::styled(roles_edit_table::cell(&tally.key, key_cells), value),
            Span::styled(
                format!(
                    "{}{}{}",
                    roles_edit_table::number(&tally.calls.to_string(), 6),
                    roles_edit_table::number(&count(Some(tally.input), tokens), 8),
                    roles_edit_table::number(&count(Some(tally.output), tokens), 8),
                ),
                body,
            ),
            Span::styled(roles_edit_table::number(&fail_text, 6), fail),
            Span::styled("  ", body),
        ];
        if bar_cells > 0 {
            spans.extend(share_bar(look, share, bar_cells));
        }
        spans.push(Span::styled(format!("{share:>3}%"), label));
        rows.push(Line::from(spans));
    }
    rows
}

/// The key column and the share bar width in cells, from the mock's layout: the key column widens
/// from 16 to 22 cells at 80 columns, and the bar takes what is left of a 20-cell block once the
/// four columns, the two-cell gap and the percent have their cells, four cells of the block spare.
fn spend_columns(width: usize) -> (usize, usize) {
    let key = if width >= 80 { 22 } else { 16 };
    let bar = width
        .saturating_sub(key + 6 + 8 + 8 + 6 + 6)
        .min(20)
        .saturating_sub(4);
    (key, bar)
}

/// The SPEND heading line: the title in the title colour, the summary in the label colour, then a
/// `─` rule in the border colour out to the tab's width.
fn spend_heading(look: &PanelLook, summary: &str, width: usize) -> Line<'static> {
    let title = Style::default()
        .fg(Color::Indexed(look.theme.panel_title))
        .add_modifier(look.column_header_style);
    let body = Style::default().fg(Color::Indexed(look.theme.panel_body));
    let label = Style::default().fg(Color::Indexed(look.theme.panel_label));
    let border = Style::default().fg(Color::Indexed(look.theme.panel_border));
    let lead = format!("SPEND  {summary} ");
    let rule = width.saturating_sub(lead.chars().count());
    let mut spans = vec![
        Span::styled("SPEND", title),
        Span::styled("  ", body),
        Span::styled(summary.to_owned(), label),
        Span::styled(" ", body),
    ];
    if rule > 0 {
        spans.push(Span::styled("─".repeat(rule), border));
    }
    Line::from(spans)
}

/// A share bar of `cells` cells at `share` percent: `━` filled in the cool meter colour, `╌` for
/// the rest, with at least one filled cell for any nonzero share as the mock's bar does.
fn share_bar(look: &PanelLook, share: usize, cells: usize) -> Vec<Span<'static>> {
    let pct = share.min(100);
    let mut filled = (pct * cells + 50) / 100;
    if pct > 0 && filled == 0 && cells > 0 {
        filled = 1;
    }
    let full = Style::default().fg(Color::Indexed(look.theme.panel_meter_cool));
    let empty = Style::default().fg(Color::Indexed(look.theme.panel_tab_dim));
    vec![
        Span::styled("━".repeat(filled), full),
        Span::styled("╌".repeat(cells - filled), empty),
    ]
}

/// The keep for the pie: each model's share of the window's tokens, as the donor shared them. When
/// any tally's token count is unknown the shares fall back to request counts, so a group the
/// journal cannot total never reads as a zero-share or a whole circle on its own.
fn shares(tallies: &[UsageTally]) -> Vec<(&str, f64)> {
    let known: Vec<(&str, f64)> = tallies
        .iter()
        .filter_map(|tally| Some((tally.key.as_str(), tally.total_tokens? as f64)))
        .collect();
    if known.len() == tallies.len() && known.iter().any(|(_, value)| *value > 0.0) {
        return known;
    }
    tallies
        .iter()
        .map(|tally| (tally.key.as_str(), tally.requests as f64))
        .collect()
}
