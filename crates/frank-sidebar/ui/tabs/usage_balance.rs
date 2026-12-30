//! The Usage tab's balance rows under the plan limits: one dim value line per balance, and a bad-style
//! notice under `lowBalanceUsd`. `human_reset` also lives here: it gives the plan limit rows their
//! "resets in" text.

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::usage::Theme;
use crate::ui::kit::wrap;

/// The dim value line per balance under the plan limits. A dollar balance under `lowBalanceUsd` also
/// gets a bad-style notice line after its value line. Each line wraps to `width` cells.
pub(super) fn balance_rows(lines: &[crate::ui::plan_quota::BalanceLine], theme: Theme, width: usize) -> Vec<Line<'static>> {
    lines
        .iter()
        .flat_map(|line| {
            let names = line
                .accounts
                .iter()
                .map(|account| crate::ui::plan_quota::account_name(account).unwrap_or_else(|| account.clone()))
                .collect::<Vec<_>>()
                .join(", ");
            let age = crate::ui::tabs::agent_subscribe::age(
                chrono::DateTime::<chrono::Utc>::from_timestamp_millis(line.observed_at_ms),
            );
            let mut rows = Vec::new();
            match line.low_under {
                Some(limit) => {
                    rows.extend(wrap(
                        Line::from(Span::styled(format!("{names}: ${:.2} usd ({age})", line.remaining), Style::default().fg(theme.dim))),
                        width,
                        width,
                        0,
                    ));
                    rows.extend(wrap(
                        Line::from(Span::styled(format!(
                            "{names}: balance ${:.2} is under lowBalanceUsd ${limit:.2} ({age})",
                            line.remaining
                        ), Style::default().fg(theme.bad))),
                        width,
                        width,
                        0,
                    ));
                }
                None => {
                    let value = if line.unit == "usd" {
                        format!("${:.2} usd", line.remaining)
                    } else {
                        format!("{:.0} {}", line.remaining, line.unit)
                    };
                    rows.extend(wrap(
                        Line::from(Span::styled(format!("{names}: {value} ({age})"), Style::default().fg(theme.dim))),
                        width,
                        width,
                        0,
                    ));
                }
            }
            rows
        })
        .collect()
}

pub(super) fn human_reset(raw: Option<&str>) -> Option<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    human_reset_at(raw, now)
}

fn human_reset_at(raw: Option<&str>, now: i64) -> Option<String> {
    let stamp = raw?.parse::<i64>().ok()?;
    let left = stamp.saturating_sub(now);
    if left <= 0 {
        return Some("reset now".to_owned());
    }
    if left < 60 {
        return Some("resets in <1m".to_owned());
    }
    let days = left / 86_400;
    let hours = (left % 86_400) / 3_600;
    let minutes = (left % 3_600) / 60;
    Some(if days > 0 {
        format!("resets in {days}d {hours}h")
    } else if hours > 0 {
        format!("resets in {hours}h {minutes}m")
    } else {
        format!("resets in {minutes}m")
    })
}
