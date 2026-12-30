use frank_tui_chat::chat::Look;
use frank_tui_chat::chat::footer::usd_text;
use frank_fmt::text::fill;

use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::Ui;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_chat_state::state::{SessionUsage, UsageTotals, session_usage};
use frank_chat_state::tree_rows::earlier_notice;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Cost,
    timing: Timing::Immediate,
    name: "cost",
    description: "Show this session's usage and cost totals",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/cost`: the session's usage and cost totals.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    ui.state.push_notice(report(
        &session_usage(&chat.tree()),
        &ui.look,
        chat.earlier_entries(),
    ));
    true
}

/// The `/cost` report: the session's totals, then one row per model when more than one ran. A
/// counter or cost that no call row reported prints `look.theme.cost_unknown_text`. Totals cover only
/// the loaded transcript window, so `earlier` entries outside it get the notice after the report.
pub(in crate) fn report(usage: &SessionUsage, look: &Look, earlier: usize) -> String {
    let totals = &usage.totals;
    let models: String = if usage.models.len() > 1 {
        usage
            .models
            .iter()
            .map(|(model, row)| {
                fill(
                    &look.theme.cost_model_row_template,
                    &[("model", model.as_str()), ("cost", &cost_cell(row, look))],
                )
            })
            .collect()
    } else {
        String::new()
    };
    let text = fill(
        &look.theme.cost_report_template,
        &[
            ("requests", &totals.requests.to_string()),
            ("input", &count_cell(totals.input, look)),
            ("output", &count_cell(totals.output, look)),
            ("cacheRead", &count_cell(totals.cache_read, look)),
            ("cacheWrite", &count_cell(totals.cache_write, look)),
            ("cost", &cost_cell(totals, look)),
            ("models", &models),
        ],
    );
    if earlier > 0 {
        format!("{text}\n{}", earlier_notice(earlier))
    } else {
        text
    }
}

pub(in crate) fn count_cell(count: Option<u64>, look: &Look) -> String {
    count.map_or_else(
        || look.theme.cost_unknown_text.clone(),
        |count| count.to_string(),
    )
}

/// The total, marked when replies with no price are left out of it. With no priced row it is the
/// unknown text alone.
pub(in crate) fn cost_cell(totals: &UsageTotals, look: &Look) -> String {
    let Some(nano) = totals.cost_nano else {
        return look.theme.cost_unknown_text.clone();
    };
    let cost = usd_text(nano, &look.footer);
    if totals.unpriced == 0 {
        return cost;
    }
    fill(
        &look.theme.cost_partial_template,
        &[("cost", &cost), ("count", &totals.unpriced.to_string())],
    )
}
