//! Usage and stop-reason mapping for the anthropic-messages protocol.
//!
//! Usage is applied from the stream's usage events, and the stop reason is mapped to Frank's reasons.
//! Cost is `ModelCost::cost_of` in frank-types, with tiers and 1h cache writes. A cache write with
//! no lifetime split is priced at the five-minute rate when the request asked for no 1h cache.

use anyhow::{Result, bail};
use frank_types::{ModelCost, StopReason, Usage};
use serde::Deserialize;

/// The usage object on `message_start` and `message_delta`. A count the wire omits or sends as null is `None`.
#[derive(Deserialize)]
pub(super) struct RawUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
    output_tokens_details: Option<OutputTokensDetails>,
}

/// The `cache_creation` object on a usage event: the one-hour share of this reply's cache writes.
#[derive(Deserialize)]
pub(super) struct CacheCreation {
    ephemeral_1h_input_tokens: Option<u64>,
}

/// The `output_tokens_details` object: the reasoning share of `output_tokens`, counted inside it.
#[derive(Deserialize)]
pub(super) struct OutputTokensDetails {
    thinking_tokens: Option<u64>,
}

/// The `stop_details` object a refusal carries.
#[derive(Deserialize)]
pub(super) struct StopDetails {
    explanation: Option<String>,
}

/// Overwrites each count `raw` carries, then recomputes the total and the cost. `asked_1h` is true
/// when the request's cache markers asked for the one-hour lifetime.
pub(super) fn apply_usage(usage: &mut Usage, raw: &RawUsage, rates: &ModelCost, asked_1h: bool) {
    if let Some(input) = raw.input_tokens {
        usage.input = Some(input);
    }
    if let Some(output) = raw.output_tokens {
        usage.output = Some(output);
    }
    if let Some(cache_read) = raw.cache_read_input_tokens {
        usage.cache_read = Some(cache_read);
    }
    if let Some(cache_write) = raw.cache_creation_input_tokens {
        usage.cache_write = Some(cache_write);
    }
    if let Some(one_hour) = raw
        .cache_creation
        .as_ref()
        .and_then(|c| c.ephemeral_1h_input_tokens)
    {
        usage.cache_write_1h = Some(one_hour);
    }
    if let Some(thinking) = raw
        .output_tokens_details
        .as_ref()
        .and_then(|details| details.thinking_tokens)
    {
        usage.reasoning = Some(thinking);
    }
    usage.total_tokens = match (
        usage.input,
        usage.output,
        usage.cache_read,
        usage.cache_write,
    ) {
        (Some(input), Some(output), Some(cache_read), Some(cache_write)) => {
            Some(input + output + cache_read + cache_write)
        }
        _ => None,
    };
    // The provider bills the five-minute rate unless the request asked for longer. The stored
    // counts keep the split unknown; only the price takes it as zero.
    usage.cost = rates.cost_of_request(usage, asked_1h);
}

/// The stop reason and, for a policy stop, the raw detail the chat shows as a refusal line.
pub(super) fn map_stop_reason(
    reason: &str,
    details: Option<&StopDetails>,
) -> Result<(StopReason, Option<String>)> {
    Ok(match reason {
        "end_turn" | "stop_sequence" => (StopReason::Stop, None),
        "pause_turn" => (StopReason::Pause, None),
        "max_tokens" => (StopReason::Length, None),
        "tool_use" => (StopReason::ToolUse, None),
        "refusal" => {
            let explanation = details
                .and_then(|details| details.explanation.as_deref())
                .filter(|text| !text.is_empty())
                .unwrap_or("The model refused to complete the request");
            (StopReason::Refusal, Some(explanation.to_owned()))
        }
        "sensitive" => (
            StopReason::Refusal,
            Some("Provider stopped with: sensitive".to_owned()),
        ),
        other => bail!("Unhandled stop reason: {other}"),
    })
}
