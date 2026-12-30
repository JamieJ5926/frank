//! The `<task-result>` envelope a settled child reaches its parent in, cut to the tool limits.

use frank_lanes::children::ChildResult;
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::truncate_head;
use serde_json::Value;

use super::TASK_RESULT;
use super::child::protocol_word;
use super::progress::fill;

/// The number of report lines a blocking `task` wait shows before pointing to the full report.
const WAIT_REPORT_LINES: usize = 45;

/// Formats a settled child for a blocking `task` wait: the first lines of its report and, when
/// more remains, the same pointer notices use, so parent context stays small.
pub(crate) fn wait_envelope(result: &ChildResult, limits: ToolLimits) -> String {
    let short = wait_head(&result.output).is_some();
    let output = if short {
        wait_excerpt_limited(&result.output, result.id.as_str(), limits)
    } else {
        result.output.clone()
    };
    // The excerpt is already cut with room reserved for the pointer, so a second cap cannot
    // remove the `read agent://<id>` address.
    let limits = if short {
        ToolLimits {
            max_lines: usize::MAX,
            max_bytes: usize::MAX,
            ..limits
        }
    } else {
        limits
    };
    envelope_with_output(result, limits, &output, short)
}

/// The first `WAIT_REPORT_LINES` lines of `report` and the bytes after them, or `None` when
/// `report` is short enough to come whole.
fn wait_head(report: &str) -> Option<(String, usize)> {
    let mut lines = report.split_inclusive('\n');
    let mut kept = String::new();
    for _ in 0..WAIT_REPORT_LINES {
        kept.push_str(lines.next()?);
    }
    if lines.next().is_none() {
        None
    } else {
        let omitted = report.len() - kept.len();
        Some((kept, omitted))
    }
}

/// The first `WAIT_REPORT_LINES` lines of `report`, followed by the pointer to the full report
/// when any line remains; shorter reports come whole.
pub(crate) fn wait_excerpt(report: &str, id: &str) -> String {
    match wait_head(report) {
        None => report.to_owned(),
        Some((kept, omitted)) => format!(
            "{}\n\n{}",
            kept.trim_end_matches('\n'),
            report_pointer(omitted, id)
        ),
    }
}

/// `wait_excerpt` with the shown head cut to `limits`, reserving room for the pointer so it is
/// never cut off by a byte cap.
fn wait_excerpt_limited(report: &str, id: &str, limits: ToolLimits) -> String {
    match wait_head(report) {
        None => report.to_owned(),
        Some((kept, omitted)) => {
            let pointer = report_pointer(omitted, id);
            let mut room = limits;
            room.max_bytes = limits.max_bytes.saturating_sub(pointer.len() + 2);
            let head = match head_cut(kept.trim_end_matches('\n'), room) {
                Some((kept, omitted)) => format!(
                    "{kept}\n\n[Output truncated: {omitted} bytes omitted. Full output preserved in tool details.]"
                ),
                None => kept.trim_end_matches('\n').to_owned(),
            };
            format!("{head}\n\n{pointer}")
        }
    }
}

fn envelope_with_output(
    result: &ChildResult,
    limits: ToolLimits,
    output: &str,
    short: bool,
) -> String {
    let status = protocol_word(result.status);
    let mut output = match head_cut(output, limits) {
        Some((kept, omitted)) => format!(
            "{kept}\n\n[Output truncated: {omitted} bytes omitted. Full output preserved in tool details.]"
        ),
        None => output.to_owned(),
    };
    if output.is_empty() && result.data.is_none() {
        output = "(no output)".to_owned();
    }
    // A truncated report points to `read agent://<id>` and its fields, so the duplicate
    // findings/data/transcript are left out just as they are in notices.
    let findings = if short {
        String::new()
    } else {
        match result.data.as_ref().and_then(findings_list) {
            Some(list) => {
                let list = match head_cut(&list, limits) {
                    Some((kept, omitted)) => format!(
                        "{kept}\n\n[Findings truncated: {omitted} bytes omitted. Full value in tool details.]"
                    ),
                    None => list,
                };
                format!("\n\nFindings:\n{list}")
            }
            None => String::new(),
        }
    };
    let data = if short {
        String::new()
    } else {
        match &result.data {
            Some(data) => {
                let mut json = String::new();
                write_collapsed(data, &output, &mut json);
                let json = match head_cut(&json, limits) {
                    Some((kept, omitted)) => format!(
                        "{kept}\n\n[Data truncated: {omitted} bytes omitted. Full value in tool details.]"
                    ),
                    None => json,
                };
                format!("\n<data>\n{json}\n</data>")
            }
            None => String::new(),
        }
    };
    let transcript = if short {
        String::new()
    } else {
        match &result.transcript {
            Some(path) => format!("\n<transcript>{}</transcript>", path.display()),
            None => String::new(),
        }
    };
    let duration = format!("{:.1}", result.duration_ms as f64 / 1000.0);
    // One pass, so a `{...}` inside the child's output or data is never replaced.
    fill(
        TASK_RESULT,
        &[
            ("agent", result.agent.as_str()),
            ("id", result.id.as_str()),
            ("status", status),
            ("duration", duration.as_str()),
            ("findings", findings.as_str()),
            ("data", data.as_str()),
            ("transcript", transcript.as_str()),
            ("output", output.as_str()),
        ],
    )
}

/// Formats a settled child for delivery to its parent as a conversation message.
///
/// The notice carries the child's facts (agent, id, status, duration) and a pointer to its full
/// report, not the report body itself. The parent reads the report with `read agent://<id>`
/// when it needs it, keeping parent context small.
pub fn completion_text(result: &ChildResult) -> String {
    let status = protocol_word(result.status);
    let duration = format!("{:.1}", result.duration_ms as f64 / 1000.0);
    let output = report_pointer(result.output.len(), result.id.as_str());
    fill(
        TASK_RESULT,
        &[
            ("agent", result.agent.as_str()),
            ("id", result.id.as_str()),
            ("status", status),
            ("duration", duration.as_str()),
            ("findings", ""),
            ("data", ""),
            ("transcript", ""),
            ("output", output.as_str()),
        ],
    )
}

/// The text a delivery holds in place of child `id`'s report of `bytes` bytes.
pub(super) fn report_pointer(bytes: usize, id: &str) -> String {
    format!(
        "{} bytes of report not shown. Read it with `read agent://{}`, a yielded field with `read agent://{}/<field>`.",
        bytes, id, id
    )
}

/// A yielded `findings` array as a numbered list: `N. [P<priority>] <title> (<file>:<line>)`, the body on
/// the next line. A field a finding lacks is left out. `None` when the data holds no findings.
fn findings_list(data: &Value) -> Option<String> {
    let findings = data.get("findings")?.as_array()?;
    let mut lines = Vec::with_capacity(findings.len() * 2);
    for (index, finding) in findings.iter().enumerate() {
        let text = |key: &str| finding.get(key).and_then(Value::as_str);
        let mut head = format!("{}. ", index + 1);
        if let Some(priority) = finding.get("priority").and_then(Value::as_f64) {
            head.push_str(&format!("[P{priority}] "));
        }
        head.push_str(text("title").unwrap_or("(untitled)"));
        if let Some(file) = text("file_path") {
            head.push_str(&format!(" ({file}"));
            if let Some(line) = finding.get("line_start").and_then(Value::as_u64) {
                head.push_str(&format!(":{line}"));
            }
            head.push(')');
        }
        lines.push(head);
        if let Some(body) = text("body") {
            lines.push(format!("   {body}"));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Appends the JSON of `value` to `out`, with repeats collapsed: a string is a repeat when its
/// trimmed text is the whole trimmed output ("same as") or occurs in the shown output on whole
/// lines ("in"). Empty strings are never repeats. The bytes equal the JSON of the collapsed tree,
/// written in one pass with no copy of the tree.
fn write_collapsed(value: &Value, output: &str, out: &mut String) {
    match value {
        Value::String(s) if !output.trim().is_empty() && s.trim() == output.trim() => {
            push_json_str(out, "(same as <output> above)");
        }
        Value::String(s) if holds_whole_lines(s.trim(), output) => {
            push_json_str(out, "(in <output> above)");
        }
        Value::String(s) => push_json_str(out, s),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_collapsed(item, output, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                push_json_str(out, key);
                out.push(':');
                write_collapsed(item, output, out);
            }
            out.push('}');
        }
        other => out.push_str(&serde_json::to_string(other).expect("a JSON value serializes")),
    }
}

/// Appends the JSON string encoding of `text` to `out`.
fn push_json_str(out: &mut String, text: &str) {
    out.push_str(&serde_json::to_string(text).expect("a JSON value serializes"));
}

/// Whether `needle` occurs in `haystack` as whole lines. A short word inside the output would
/// otherwise stand in for a value that merely contains it, so an occurrence counts only when
/// it starts the text or follows a newline, and ends the text or precedes a newline.
fn holds_whole_lines(needle: &str, haystack: &str) -> bool {
    let bytes = haystack.as_bytes();
    !needle.is_empty()
        && haystack.match_indices(needle).any(|(at, _)| {
            let end = at + needle.len();
            (at == 0 || bytes[at - 1] == b'\n') && (end == bytes.len() || bytes[end] == b'\n')
        })
}

/// The head of `text` that fits the output limits and the bytes cut from it, or `None` when
/// `text` fits. When the first line alone exceeds `maxBytes`, the head is its first `maxBytes`
/// bytes, as pi's `truncateParallelOutput` keeps them.
fn head_cut(text: &str, limits: ToolLimits) -> Option<(String, usize)> {
    let truncation = truncate_head(text, limits);
    if !truncation.truncated {
        return None;
    }
    let kept = if truncation.first_line_exceeds_limit {
        head_bytes(text, limits.max_bytes).to_owned()
    } else {
        truncation.content
    };
    let omitted = truncation.total_bytes - kept.len();
    Some((kept, omitted))
}

/// The longest prefix of `text` within `max_bytes` that ends on a char boundary (pi
/// `truncateParallelOutput`, index.ts:197-200).
fn head_bytes(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

