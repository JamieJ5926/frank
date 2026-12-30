//! The large-output gate: a tool result that does not fit what is left of the model's context window
//! is dropped, and the model reads a CONTEXT LIMIT message in its place. A result that fits is always
//! returned, also one that crosses the compaction threshold: compaction runs before the next request.
//!
//! Ported from the reference overflow guard whose files the commit's Source line names.

use frank_tool_trait::types::AgentToolResult;
use frank_types::{CONTEXT_LIMIT_PREFIX, TextContent, UserContent, status_phrase};

/// The context the gate measures a result against, read once before a batch of tool calls runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputBudget {
    /// The tokens already in the context.
    pub used_tokens: u64,
    /// The model's real context window.
    pub window_tokens: u64,
    /// The estimate's chars-per-token ratio.
    pub chars_per_token: u64,
    /// The character count the estimate gives each image part, as compaction counts it.
    pub image_chars: u64,
}

/// The UTF-16 code units in `text`, the unit both this estimate and the compaction measure count.
fn utf16_units(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

/// The token estimate of a result: UTF-16 code units summed over every `UserContent::Text` part
/// plus `image_chars` for each Image part, divided by `chars_per_token` rounding up. The same
/// measure as `blocks_chars` and `estimate_tokens` in frank-session's compaction.
fn estimate_tokens(content: &[UserContent], chars_per_token: u64, image_chars: u64) -> u64 {
    let chars: u64 = content
        .iter()
        .map(|part| match part {
            UserContent::Text(text) => utf16_units(&text.text),
            UserContent::Image(_) => image_chars,
        })
        .sum();
    chars.div_ceil(chars_per_token)
}

/// A token count in thousands with one decimal, as the gate's messages print it.
fn k(tokens: u64) -> String {
    format!("{:.1}", tokens as f32 / 1000.0)
}

/// Checks `result` against `budget` and returns what the context gets. `batch_tokens` is what the
/// batch's earlier results already added, and grows by what this one adds.
///
/// The result is returned unchanged when the budget is unset or it fits what is left of the window.
/// Otherwise its output is dropped and a CONTEXT LIMIT message says so, unless the message is no
/// shorter than the result. `details`, `is_error` and `terminate` are kept in every path.
pub fn guard(
    mut result: AgentToolResult,
    budget: OutputBudget,
    batch_tokens: &mut u64,
) -> AgentToolResult {
    if budget.chars_per_token == 0 || budget.window_tokens == 0 {
        return result;
    }
    let output_tokens =
        estimate_tokens(&result.content, budget.chars_per_token, budget.image_chars);
    let used = budget.used_tokens;
    let room = budget.window_tokens.saturating_sub(used + *batch_tokens);
    if output_tokens <= room {
        *batch_tokens += output_tokens;
        return result;
    }
    let text = format!(
        "{CONTEXT_LIMIT_PREFIX}the call finished{}, but its output (~{}k tokens) was dropped because it does not fit what is left of the context window ({}k/{}k tokens used). Do not repeat a call with side effects: it already ran. If you need the output, run a narrower read-only query.",
        status_phrase(result.details.as_ref(), result.is_error),
        k(output_tokens),
        (used + *batch_tokens) / 1000,
        budget.window_tokens / 1000,
    );
    if output_tokens <= utf16_units(&text).div_ceil(budget.chars_per_token) {
        *batch_tokens += output_tokens;
        return result;
    }
    result.content = vec![UserContent::Text(TextContent { text })];
    result
}
