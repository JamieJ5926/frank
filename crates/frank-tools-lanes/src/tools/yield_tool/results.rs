//! The two helpers every `yield` refusal path shares: the consecutive-failure counter and the tool error
//! that carries one message back to the child.

use std::borrow::Cow;
use std::cell::Cell;

use frank_tool_trait::types::AgentToolResult;
use frank_types::{TextContent, UserContent};
use serde_json::{Map, Value, json};

/// The verdict fields of a yield level that `resolved_report` does not descend past.
const VERDICT_FIELDS: [&str; 5] = ["details", "summary", "architecture", "files", "explanation"];

/// The report a yield payload carries: its non-blank `report`, else the report inside its `data` (an object, or
/// the JSON text of one), read down at most four levels. A level with a verdict field of its own is not descended.
pub(super) fn resolved_report(payload: &Value) -> Option<String> {
    let mut level = Cow::Borrowed(payload);
    for _ in 0..4 {
        let object = level.as_object()?;
        if let Some(report) = object
            .get("report")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            return Some(report.to_owned());
        }
        if VERDICT_FIELDS.iter().any(|key| object.contains_key(*key)) {
            return None;
        }
        level = match object.get("data")? {
            inner @ Value::Object(_) => Cow::Owned(inner.clone()),
            Value::String(text) => Cow::Owned(
                serde_json::from_str::<Value>(text.trim())
                    .ok()
                    .filter(Value::is_object)?,
            ),
            _ => return None,
        };
    }
    None
}

/// Counts one more consecutive failure and returns the new count.
pub(super) fn bump(counter: &Cell<u32>) -> u32 {
    let next = counter.get().saturating_add(1);
    counter.set(next);
    next
}

/// A refusal carrying one text message. `terminate` ends the child, and `details.yield.status` tells
/// the parent which kind: `exhausted` when the child is stopped, `retry` when it may submit again.
pub(super) fn error_result(text: String, terminate: bool) -> AgentToolResult {
    let status = if terminate { "exhausted" } else { "retry" };
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details: Some(json!({ "yield": { "status": status } })),
        is_error: true,
        terminate,
    }
}

/// A refusal the child may retry: a tool error whose `details.yield` carries the `case` it was refused for, so the
/// next `yield` can count the earlier refusals of that case from the journal.
pub(super) fn refusal(text: String, case: &str) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details: Some(json!({ "yield": { "status": "retry", "case": case } })),
        is_error: true,
        terminate: false,
    }
}

/// Stamps an accepted `BLOCKED` result the cap let through: `details.yield.blocked_accepted_over` names the
/// case. The tool writes it, so a reader of the result never matches the report text to learn it.
pub(super) fn mark_blocked_cap(accepted: &mut AgentToolResult, case: &str) {
    let details = accepted.details.get_or_insert_with(|| json!({}));
    details["yield"]["blocked_accepted_over"] = json!(case);
}

/// Appends `line` to an accepted result's report, where a reader of the result finds it. The result's
/// `details.data` is the payload object, or a bare string the last reply stored. A bare string that is the
/// JSON text of a report object becomes that object first, so the result has one shape for every reader.
/// The line goes into the payload's own `report` string; otherwise into the report its `data` carries: the
/// JSON text of a report object, rewritten with the line, or an object with a `report` string. The payload
/// gets no new key, since a schema-checked payload keeps its shape. A result with no report keeps the line
/// as a text part of its own.
pub(super) fn append_report_line(accepted: &mut AgentToolResult, line: &str) {
    if let Some(data) = accepted
        .details
        .as_mut()
        .and_then(|details| details.get_mut("data"))
    {
        objectify_report(data);
    }
    let appended = match accepted
        .details
        .as_mut()
        .and_then(|details| details.get_mut("data"))
    {
        Some(Value::Object(payload)) => append_to_payload(payload, line),
        Some(Value::String(text)) => {
            push_line(text, line);
            true
        }
        _ => false,
    };
    if !appended {
        accepted.content.push(UserContent::Text(TextContent {
            text: line.to_owned(),
        }));
    }
}

/// Appends `line` to the report a payload object carries: its top-level `report` string, else the report
/// inside its `data`. `false` when it carries neither.
fn append_to_payload(payload: &mut Map<String, Value>, line: &str) -> bool {
    if let Some(Value::String(report)) = payload.get_mut("report") {
        push_line(report, line);
        return true;
    }
    match payload.get_mut("data") {
        Some(Value::String(text)) => {
            let Ok(Value::Object(mut inner)) = serde_json::from_str::<Value>(text.trim()) else {
                return false;
            };
            let Some(Value::String(report)) = inner.get_mut("report") else {
                return false;
            };
            push_line(report, line);
            let Ok(rewritten) = serde_json::to_string(&inner) else {
                return false;
            };
            *text = rewritten;
            true
        }
        Some(Value::Object(nested)) => match nested.get_mut("report") {
            Some(Value::String(report)) => {
                push_line(report, line);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// A `data` string that is the JSON text of an object with a string `report` becomes that object.
fn objectify_report(data: &mut Value) {
    let Value::String(text) = data else {
        return;
    };
    if let Ok(object @ Value::Object(_)) = serde_json::from_str::<Value>(text.trim())
        && object.get("report").is_some_and(Value::is_string)
    {
        *data = object;
    }
}

fn push_line(text: &mut String, line: &str) {
    text.push('\n');
    text.push_str(line);
}
