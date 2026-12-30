//! The progress card a running `task` call draws: one row per child, the header above them, and
//! the text each row's status, usage and last tool read as.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use frank_tool_trait::types::{AgentToolResult, ToolUpdate};
use frank_types::{JsonObject, TextContent, Usage, UserContent};
use serde_json::Value;

use frank_lanes::children::{ChildResult, ChildStatus, LaneProgress};
use frank_fmt::token_format::format_tokens;
use frank_theme::chat_theme::{Look, TaskLook};

use super::NANO_PER_USD;
use super::TASK_PROGRESS;
use super::card::LANE_TEXT_COLUMNS;
use super::child::{TaskDetails, TaskTranscript, TaskTranscripts};

/// One child's row on the progress card: its result so far and the tool it last started.
#[derive(Clone)]
pub(super) struct ChildProgress {
    pub(super) result: ChildResult,
    pub(super) last_tool: Option<String>,
}

/// Every child of one `task` call, and the theme keys the card reads. Each child's event callback
/// writes its row and the emitter reads them all; the future is single-threaded, so `RefCell` is
/// enough.
pub(super) struct Card {
    pub(super) rows: RefCell<Vec<ChildProgress>>,
    pub(super) look: TaskLook,
}

pub(super) type Progress = Rc<Card>;

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// Writes what a running child has done so far into its row: the time it has run and, when the
/// daemon answered, its counts and last tool. Returns the child's model when the row did not hold
/// it yet.
pub(super) fn note_progress(
    progress: &Progress,
    index: usize,
    started: Instant,
    seen: Option<LaneProgress>,
) -> Option<String> {
    let mut rows = progress.rows.borrow_mut();
    let row = &mut rows[index];
    row.result.duration_ms = elapsed_ms(started);
    let seen = seen?;
    row.result.turns = u32::try_from(seen.turns).unwrap_or(u32::MAX);
    row.result.tool_count = u32::try_from(seen.tools).unwrap_or(u32::MAX);
    row.result.tokens = seen.tokens;
    if let Some(transcript) = seen.transcript {
        row.result.transcript = Some(transcript);
    }
    row.last_tool = seen
        .last_tool
        .map(|tool| tool_summary(&tool.name, &tool.args, &progress.look));
    row.result.action = row.last_tool.clone().or(seen.action);
    let model = seen.model.filter(|model| *model != row.result.model)?;
    row.result.model.clone_from(&model);
    Some(model)
}

/// Writes a child's final status into its row and returns the row's result. The card's next
/// update carries it.
pub(super) fn settle(
    progress: &Progress,
    index: usize,
    finished: (ChildStatus, String, Option<String>),
    started: Instant,
) -> ChildResult {
    let (status, output, error) = finished;
    let mut rows = progress.rows.borrow_mut();
    let result = &mut rows[index].result;
    result.status = status;
    result.output = output;
    result.error = error;
    result.duration_ms = elapsed_ms(started);
    result.clone()
}

/// One child's row as a progress or wait update carries it. Every update re-sends every row, so a
/// row holds no task, brief, data or transcript text: the card keeps the brief it drew
/// from the call's own result, and the path rides the transcript list. The output keeps twice the
/// columns the card shows: the card unescapes the text before it cuts, and an escape pair shrinks to
/// one column. The card also trims trailing whitespace, so a long run of spaces inside the cut can
/// shorten what it shows. The error stays whole: the panel roster takes a failed child's error from
/// the row.
fn slim_row(mut result: ChildResult) -> ChildResult {
    let keep = 2 * (LANE_TEXT_COLUMNS + 1);
    result.task = String::new();
    result.brief = None;
    result.data = None;
    result.transcript = None;
    result.output = result.output.chars().take(keep).collect();
    result
}

/// Sends every running child's transcript path as its own update with no rows, cumulative and
/// sent on every call, even when the list is empty.
pub(super) fn emit_transcripts(progress: &Progress, send: ToolUpdate<'_>) {
    let update = {
        let rows = progress.rows.borrow();
        let transcripts = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.result.status == ChildStatus::Running)
            .filter_map(|(index, row)| {
                Some(TaskTranscript {
                    index,
                    id: row.result.id.clone(),
                    transcript: row.result.transcript.clone()?,
                })
            })
            .collect();
        AgentToolResult {
            content: vec![],
            details: Some(
                serde_json::to_value(TaskTranscripts { transcripts })
                    .expect("task details are plain data and serialize"),
            ),
            is_error: false,
            terminate: false,
        }
    };
    send(update);
}

/// Sends the card its header and one line per child, with every child's result so far as details.
pub(super) fn emit(progress: &Progress, send: ToolUpdate<'_>) {
    let update = {
        let rows = progress.rows.borrow();
        let details = TaskDetails {
            results: rows
                .iter()
                .map(|row| slim_row(row.result.clone()))
                .collect(),
            running: Vec::new(),
        };
        let text = progress_text(&rows, &progress.look);
        AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: Some(
                serde_json::to_value(details).expect("task details are plain data and serialize"),
            ),
            is_error: false,
            terminate: false,
        }
    };
    send(update);
}

/// The card update a `task wait` call emits while it waits: each selected child's row as details,
/// which the card draws as lanes. The header is fixed; the rows carry the state. Each wake re-sends
/// every row, so the rows are slimmed as a progress update's are: the wait's final result
/// carries the task and brief text.
pub(super) fn wait_update(results: Vec<ChildResult>) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent {
            text: "Waiting for the selected children.".to_owned(),
        })],
        details: Some(
            serde_json::to_value(TaskDetails {
                results: results.into_iter().map(slim_row).collect(),
                running: Vec::new(),
            })
            .expect("task details are plain data and serialize"),
        ),
        is_error: false,
        terminate: false,
    }
}

fn progress_text(rows: &[ChildProgress], look: &Look) -> String {
    let finished = rows
        .iter()
        .filter(|row| row.result.status != ChildStatus::Running)
        .count();
    let header = render(
        task_progress_line("header"),
        &[
            ("done", finished.to_string().as_str()),
            ("total", rows.len().to_string().as_str()),
            ("running", (rows.len() - finished).to_string().as_str()),
        ],
    );
    let mut lines = vec![header];
    lines.extend(rows.iter().map(|row| child_line(row, look)));
    lines.join("\n")
}

pub(super) fn child_line(row: &ChildProgress, look: &Look) -> String {
    let result = &row.result;
    let tools = result.tool_count.to_string();
    let usage = usage_text(&result.usage, look);
    render(
        task_progress_line("child"),
        &[
            ("agent", result.agent.as_str()),
            ("name", result.name.as_deref().unwrap_or("")),
            ("status", display_word(result.status, look)),
            ("tools", tools.as_str()),
            ("usage", usage.as_str()),
            ("last_tool", row.last_tool.as_deref().unwrap_or("")),
        ],
    )
}

/// Input and output tokens and cost, each omitted when unknown (pi `formatUsageStats`).
fn usage_text(usage: &Usage, look: &Look) -> String {
    let input = usage
        .input
        .map(|count| format_tokens(count, &frank_theme::chat_theme::task_token_format(look)))
        .unwrap_or_default();
    let output = usage
        .output
        .map(|count| format_tokens(count, &frank_theme::chat_theme::task_token_format(look)))
        .unwrap_or_default();
    let cost = usage
        .cost
        .total()
        .map(|cost| {
            format!(
                "{:.*}",
                look.task_cost_decimals,
                cost.0 as f64 / NANO_PER_USD
            )
        })
        .unwrap_or_default();
    render(
        task_progress_line("usage"),
        &[
            ("input", input.as_str()),
            ("output", output.as_str()),
            ("cost", cost.as_str()),
        ],
    )
    .trim()
    .to_owned()
}

/// The status word on the progress card, from the `task...Word` theme keys.
pub(super) fn display_word(status: ChildStatus, look: &Look) -> &str {
    match status {
        ChildStatus::Running => &look.task_running_word,
        ChildStatus::Completed => &look.task_completed_word,
        ChildStatus::Failed => &look.task_failed_word,
        ChildStatus::Cancelled => &look.task_cancelled_word,
        ChildStatus::Budget => &look.task_budget_word,
    }
}

/// The line of `task_progress.md` whose key is `key`. A missing key renders empty rather than
/// panicking in the middle of a run.
fn task_progress_line(key: &str) -> &'static str {
    TASK_PROGRESS
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(": "))
        .unwrap_or("")
}

/// Fills a progress template. A `[...]` group renders only when every `{key}` inside it has a
/// non-empty value, so an absent name or usage takes its separator with it.
fn render(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('[') {
        out.push_str(&fill(&rest[..open], values));
        let after = &rest[open + 1..];
        let (group, tail) = after.split_once(']').unwrap_or((after, ""));
        if placeholders(group).all(|key| lookup(values, key).is_some_and(|value| !value.is_empty()))
        {
            out.push_str(&fill(group, values));
        }
        rest = tail;
    }
    out.push_str(&fill(rest, values));
    out
}

/// Replaces each `{key}` in `text` in one pass, so a value is never scanned for placeholders.
pub(super) fn fill(text: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, piece) in text.split('{').enumerate() {
        if index == 0 {
            out.push_str(piece);
            continue;
        }
        match piece
            .split_once('}')
            .and_then(|(key, tail)| lookup(values, key).map(|value| (value, tail)))
        {
            Some((value, tail)) => {
                out.push_str(value);
                out.push_str(tail);
            }
            None => {
                out.push('{');
                out.push_str(piece);
            }
        }
    }
    out
}

fn placeholders(text: &str) -> impl Iterator<Item = &str> {
    text.split('{')
        .skip(1)
        .filter_map(|piece| piece.split_once('}').map(|(key, _)| key))
}

fn lookup<'v>(values: &[(&str, &'v str)], key: &str) -> Option<&'v str> {
    values
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, value)| *value)
}

/// `tool arg-summary` for a child's last tool: its main argument, flattened to one line and
/// cut short (pi `formatToolCall`). A tool with no main argument shows its arguments as JSON.
pub fn tool_summary(name: &str, args: &JsonObject, look: &Look) -> String {
    let key = match name {
        "bash" => "command",
        "read" | "write" | "edit" | "ls" => "path",
        "grep" | "find" => "pattern",
        _ => "",
    };
    let arg = match args.get(key).and_then(Value::as_str) {
        Some(text) => text.to_owned(),
        None if name == "ls" => ".".to_owned(),
        None => Value::Object(args.clone()).to_string(),
    };
    let flat: String = arg
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    format!("{name} {}", cut(&flat, look.task_last_tool_chars))
}

fn cut(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_owned(),
    }
}
