//! What `grep`, `find` and `ls` share in pi: a text result, and the bracketed notice footer that
//! follows byte-only truncation (the match, result or entry limit has already capped the rows).

use frank_tool_trait::types::AgentToolResult;
use frank_types::{TextContent, UserContent};
use serde_json::{Map, Value, json};

use crate::spill::Spill;
use frank_fmt::format::{HeadTail, OMISSION_MARKER, truncate_head_tail};
use frank_fmt::truncate::ToolLimits;
use frank_fmt::truncate::{TruncatedBy, TruncationResult, format_size, truncate_head};

pub fn text_result(text: String) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details: None,
        is_error: false,
        terminate: false,
    }
}

/// Notices for the footer, in the order pi prints them, and the `details` entries that go with
/// them.
#[derive(Default)]
pub struct Notices {
    texts: Vec<String>,
    details: Map<String, Value>,
}

impl Notices {
    pub fn add(&mut self, text: String, detail_key: &str, detail: Value) {
        self.texts.push(text);
        self.details.insert(detail_key.to_owned(), detail);
    }

    /// Cuts `raw` to `limits.max_bytes` and notes the cut. Pi passes `maxLines: MAX_SAFE_INTEGER`
    /// here, so the configured line limit does not apply. When `spill` takes the full text, the
    /// cut keeps both ends and the notice names the spilled result, which `read` pages through. Otherwise
    /// only the head is kept.
    pub fn truncate_bytes(&mut self, raw: &str, limits: ToolLimits, spill: &Spill) -> String {
        if raw.len() <= limits.max_bytes {
            return raw.to_owned();
        }
        if spill.is_enabled()
            && let Ok(handle) = spill.save_result(raw)
            && let Some(cut) = truncate_head_tail(raw, limits.max_bytes)
        {
            self.add(
                format!(
                    "Showing first {} and last {} of {} lines ({} omitted). Full output: {}",
                    cut.head_lines,
                    cut.tail_lines,
                    cut.total_lines,
                    format_size(cut.omitted_bytes),
                    crate::spill::artifact_url(&handle),
                ),
                "truncation",
                head_tail_details(&cut),
            );
            self.details
                .insert("fullOutputHandle".to_owned(), json!(handle));
            return format!("{}{OMISSION_MARKER}{}", cut.head, cut.tail);
        }
        let truncation = truncate_head(
            raw,
            ToolLimits {
                max_lines: 9_007_199_254_740_991, // pi's MAX_SAFE_INTEGER
                ..limits
            },
        );
        self.add(
            format!("{} limit reached", format_size(limits.max_bytes)),
            "truncation",
            truncation_details(&truncation),
        );
        truncation.content
    }

    pub fn into_result(self, mut output: String) -> AgentToolResult {
        if !self.texts.is_empty() {
            output.push_str(&format!("\n\n[{}]", self.texts.join(". ")));
        }
        let mut result = text_result(output);
        if !self.details.is_empty() {
            result.details = Some(Value::Object(self.details));
        }
        result
    }
}

/// `TruncationResult` with pi's field names, as the `details.truncation` value.
fn truncation_details(truncation: &TruncationResult) -> Value {
    json!({
        "content": truncation.content,
        "truncated": truncation.truncated,
        "truncatedBy": truncation.truncated_by.map(|by| match by {
            TruncatedBy::Lines => "lines",
            TruncatedBy::Bytes => "bytes",
        }),
        "totalLines": truncation.total_lines,
        "totalBytes": truncation.total_bytes,
        "outputLines": truncation.output_lines,
        "outputBytes": truncation.output_bytes,
        "lastLinePartial": truncation.last_line_partial,
        "firstLineExceedsLimit": truncation.first_line_exceeds_limit,
        "maxLines": truncation.max_lines,
        "maxBytes": truncation.max_bytes,
    })
}

/// `HeadTail` with the `details.truncation` shape for a result that spilled.
fn head_tail_details(cut: &HeadTail) -> Value {
    json!({
        "truncated": true,
        "truncatedBy": "bytes",
        "totalLines": cut.total_lines,
        "totalBytes": cut.total_bytes,
        "outputLines": cut.head_lines + cut.tail_lines,
        "outputBytes": cut.head.len() + cut.tail.len(),
        "omittedBytes": cut.omitted_bytes,
    })
}
