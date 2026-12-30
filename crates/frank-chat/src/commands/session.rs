use frank_tui::{visible_width, wrap_text_with_ansi};
use frank_tui_chat::chat::Look;
use frank_fmt::text::fill;

use super::cost::{cost_cell, count_cell};
use super::entries::{Command, CommandDef, Timing, no_arguments};
use crate::app::{Next, Ui};
use crate::cmd_session;
use frank_chat_remote::remote::RemoteChat as Chat;
use frank_chat_state::state::session_usage;
use frank_chat_state::tree_rows::earlier_notice;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Session,
    timing: Timing::Immediate,
    name: "session",
    description: "Show session info and stats",
    argument_hint: None,
    arguments: no_arguments,
}];

/// `/session`: the session's file, id, name and model, with its usage totals.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &Chat, _rest: &str) -> bool {
    ui.state.push_notice(report(chat, &ui.look));
    let earlier = chat.earlier_entries();
    if earlier > 0 {
        ui.state.push_notice(earlier_notice(earlier));
    }
    true
}

/// `/session delete`: removes the session, then settles the extensions it leaves behind.
pub(in crate) async fn delete(ui: &mut Ui<'_>, chat: &mut Chat) -> anyhow::Result<Next> {
    cmd_session::delete(chat, &mut ui.state).await;
    ui.settle_extensions(chat);
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}

/// The columns a report row may fill on an 80-column screen, beside the transcript's scrollbar.
const REPORT_COLUMNS: usize = 78;

/// `value` wrapped for its `placeholder` in `template`, with every later row indented to the column
/// the value starts in, so a long path stays in the value column.
fn hang(look: &Look, placeholder: &str, value: &str) -> String {
    let before = look
        .theme
        .session_report_template
        .lines()
        .find_map(|line| line.split_once(placeholder))
        .map_or("", |(before, _)| before);
    let column = visible_width(before);
    let room = REPORT_COLUMNS
        .saturating_sub(visible_width(&look.theme.notice_lead) + column)
        .max(1);
    let indent = format!("\n{}", " ".repeat(column));
    wrap_text_with_ansi(value, room).join(indent.as_str())
}

/// The `/session` report: the session's file, id, name and model, the message count, then the
/// usage totals as `/cost` prints them.
fn report(chat: &Chat, look: &Look) -> String {
    let session_id = chat.session_id();
    let name = chat
        .session_name()
        .unwrap_or_else(|| look.theme.session_unnamed_text.clone());
    let saved = chat.session_file();
    let in_memory = saved.is_none();
    let file = saved.map_or_else(
        || look.theme.session_in_memory_text.clone(),
        |path| path.display().to_string(),
    );
    let id = if in_memory {
        look.theme.session_in_memory_text.clone()
    } else {
        session_id.unwrap_or_else(|| look.theme.session_in_memory_text.clone())
    };
    let model = format!("{}/{}", chat.provider(), chat.model_id());
    let messages = chat.branch_messages().len().to_string();
    let usage = session_usage(&chat.tree());
    let totals = &usage.totals;
    fill(
        &look.theme.session_report_template,
        &[
            ("file", &hang(look, "{file}", &file)),
            ("id", &id),
            ("name", &hang(look, "{name}", &name)),
            ("model", &hang(look, "{model}", &model)),
            ("messages", &messages),
            ("requests", &totals.requests.to_string()),
            ("input", &count_cell(totals.input, look)),
            ("output", &count_cell(totals.output, look)),
            ("cacheRead", &count_cell(totals.cache_read, look)),
            ("cacheWrite", &count_cell(totals.cache_write, look)),
            ("cost", &cost_cell(totals, look)),
        ],
    )
}
