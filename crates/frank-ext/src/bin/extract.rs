//! `frank-extract`: the `extract` tool. Strips pasted terminal output from a message and keeps what the
//! user typed. For pasted output only; a file the user wants unchanged must not go through it.
//!
//! Two env keys set the thresholds, each a whole number: `FRANK_EXTRACT_BOX_RUN_MIN` (default 3) and
//! `FRANK_EXTRACT_QUOTE_RUN_MIN` (default 3). Started with no args it serves the extension wire.

use std::process::ExitCode;

use frank_ext::Extension;
use frank_ext::Host;
use frank_ext::Manifest;
use frank_ext::Tool;
use frank_ext::ToolCall;
use frank_ext::ToolResult;
use frank_ext::error_result;
use frank_ext::serve;
use frank_ext::text_result;
use frank_ext_wire as _;
use frank_types as _;
use serde_json::Value;
use serde_json::json;
use tokio as _;

const PASTE_LEAD: &[char] = &[
    '│', '╭', '╰', '╮', '╯', '├', '└', '┌', '┐', '┘', '┤', '─', '▾', '▸',
];
/// A box run is dropped only if one of its lines starts with a corner or tree glyph.
const BOX_RUN_ANCHOR: &[char] = &['╭', '╮', '╰', '╯', '├', '└', '▾', '▸'];
const FILE_OPEN: &str = "<file name=";
const FILE_CLOSE: &str = "</file>";
const EMPTY_RESULT: &str = "(no content left after stripping pasted noise)";

struct Extract;

impl Extension for Extract {
    fn manifest(&self) -> Manifest {
        Manifest::new("extract").tool(Tool {
            name: "extract".to_owned(),
            description: "Strips pasted terminal output from text and keeps what the user typed. It \
                removes <file name=...> ... </file> blocks (text after the closing tag is kept), runs of \
                box-drawing lines that start with a corner or tree glyph, and runs of consecutive '>' quote \
                lines that are followed by typed text. Leading and trailing blank lines are trimmed. Use it \
                only for pasted terminal output; never for a file the user wants unchanged."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "The pasted text to clean",
                    },
                },
                "required": ["text"],
            }),
        })
    }

    async fn call_tool(&self, call: ToolCall, _host: Host) -> ToolResult {
        let thresholds = match thresholds() {
            Ok(thresholds) => thresholds,
            Err(message) => return error_result(message),
        };
        let Some(text) = call.arguments.get("text").and_then(Value::as_str) else {
            return error_result("extract needs a text argument");
        };
        let cleaned = strip_pasted_noise(text, &thresholds);
        text_result(cleaned.unwrap_or_else(|| EMPTY_RESULT.to_owned()))
    }
}

fn main() -> ExitCode {
    serve(Extract)
}

struct Thresholds {
    box_run_min: usize,
    quote_run_min: usize,
}

fn thresholds() -> Result<Thresholds, String> {
    Ok(Thresholds {
        box_run_min: threshold("FRANK_EXTRACT_BOX_RUN_MIN")?,
        quote_run_min: threshold("FRANK_EXTRACT_QUOTE_RUN_MIN")?,
    })
}

/// Reads one threshold from the environment; unset means 3.
fn threshold(key: &str) -> Result<usize, String> {
    match std::env::var(key) {
        Ok(value) => value
            .parse()
            .map_err(|_| format!("{key} must be a whole number, got `{value}`")),
        Err(std::env::VarError::NotPresent) => Ok(3),
        Err(std::env::VarError::NotUnicode(value)) => Err(format!(
            "{key} must be a whole number, got `{}`",
            value.to_string_lossy()
        )),
    }
}

/// Removes each `<file name=` ... `</file>` block, pairing every opener with its own
/// closer. The opener must be alone on its line: only spaces before it and nothing
/// after its closing `>`. Any other opener, or one with no closer, is kept.
fn cut_file_blocks(text: &str) -> String {
    let mut out = String::new();
    let mut pos = 0;
    // Where the line-start check may look back to: the end of the last removed block, or the
    // opener that was kept. A kept opener is text, so no later opener on its line is alone; this
    // stops each one from scanning its line again.
    let mut floor = 0;
    while let Some(rel) = text[pos..].find(FILE_OPEN) {
        let idx = pos + rel;
        let alone = blank_run_start(text, floor, idx).filter(|_| tag_alone(text, idx));
        let Some(start) = alone else {
            out.push_str(&text[pos..idx + FILE_OPEN.len()]);
            pos = idx + FILE_OPEN.len();
            floor = idx;
            continue;
        };
        let Some(close) = text[idx..].find(FILE_CLOSE) else {
            break;
        };
        out.push_str(&text[pos..start]);
        pos = idx + close + FILE_CLOSE.len();
        floor = pos;
    }
    out.push_str(&text[pos..]);
    out
}

/// The start of the blank run before `idx`, looking back no further than `floor`: `Some` when only
/// whitespace lies between `idx` and the start of its line (or `floor`), `None` when other text comes
/// first. It reads only that run, so a line of openers costs one step per opener.
fn blank_run_start(text: &str, floor: usize, idx: usize) -> Option<usize> {
    let mut start = idx;
    for (at, ch) in text[floor..idx].char_indices().rev() {
        if ch == '\n' {
            return Some(floor + at + 1);
        }
        if !ch.is_whitespace() {
            return None;
        }
        start = floor + at;
    }
    Some(start)
}

/// Whether the opener at `idx` is the only thing after its line's `>`: nothing but whitespace
/// follows the first `>` before the end of the line.
fn tag_alone(text: &str, idx: usize) -> bool {
    let eol = text[idx..].find('\n').map_or(text.len(), |n| idx + n);
    text[idx..eol]
        .find('>')
        .is_some_and(|gt| text[idx + gt + 1..eol].trim().is_empty())
}

/// Strips pasted tool/agent output and launcher prompts, keeping what the user typed.
/// When unsure it keeps the line. Returns None when nothing typed remains.
fn strip_pasted_noise(text: &str, settings: &Thresholds) -> Option<String> {
    let cut = cut_file_blocks(text);
    let lines: Vec<&str> = cut.split('\n').collect();
    let is_box = |line: &str| line.trim_start().starts_with(PASTE_LEAD);
    let is_quote = |line: &str| line.trim_start().starts_with('>');
    let mut drop = vec![false; lines.len()];

    let mut i = 0;
    while i < lines.len() {
        let mut j = i;
        while j < lines.len()
            && is_box(lines[j]) == is_box(lines[i])
            && (is_box(lines[i]) || j == i)
        {
            j += 1;
        }
        let anchored = lines[i..j]
            .iter()
            .any(|l| l.trim_start().starts_with(BOX_RUN_ANCHOR));
        if is_box(lines[i]) && j - i >= settings.box_run_min && anchored {
            drop[i..j].iter_mut().for_each(|d| *d = true);
        }
        i = j.max(i + 1);
    }

    // The last typed line: a quote run has typed text after it exactly when its end is at or before this.
    let last_typed = lines
        .iter()
        .rposition(|l| !l.trim().is_empty() && !is_quote(l) && !is_box(l));

    let mut i = 0;
    while i < lines.len() {
        if !is_quote(lines[i]) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < lines.len() && is_quote(lines[j]) {
            j += 1;
        }
        let typed_after = last_typed.is_some_and(|last| last >= j);
        if j - i >= settings.quote_run_min && typed_after {
            drop[i..j].iter_mut().for_each(|d| *d = true);
        }
        i = j;
    }

    let kept: Vec<&str> = lines
        .iter()
        .zip(&drop)
        .filter(|(_, d)| !**d)
        .map(|(l, _)| *l)
        .collect();
    let is_blank = |l: &str| l.trim().is_empty();
    let start = kept.iter().position(|l| !is_blank(l)).unwrap_or(kept.len());
    let end = kept
        .iter()
        .rposition(|l| !is_blank(l))
        .map_or(start, |last| last + 1);
    if start == end {
        None
    } else {
        Some(kept[start..end].join("\n"))
    }
}
