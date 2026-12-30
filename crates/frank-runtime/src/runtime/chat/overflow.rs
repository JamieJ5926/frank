//! Which failed or truncated replies are a context overflow that the turn recovers from by
//! compacting and retrying, so the session leaves them out.

use super::*;

/// Whether `message` is the failed attempt of a context overflow, which the session leaves out.
/// The run's failure code decides when it has one (an HTTP 413 has no body to read). A stream
/// error reply has no code, so its text decides: `overflow_body` strips the
/// `model '…' request failed (HTTP …): ` prefix and reads the body. A quota wording is never an
/// overflow.
pub(super) fn is_overflow_failure(message: &Message, code: Option<FailureCode>) -> bool {
    match message {
        Message::Assistant(reply) => {
            reply.stop_reason == StopReason::Error
                && (code == Some(FailureCode::ContextWindowExceeded)
                    || reply.error_message.as_deref().is_some_and(overflow_body))
        }
        _ => false,
    }
}

/// A `Length` reply that fills the window and calls no tool. The session leaves it out and the run
/// is retried after compaction.
pub(super) fn recoverable_length(
    message: &Message,
    window: Option<u64>,
    max_tokens: Option<u32>,
    percent: u64,
) -> bool {
    match (message, window, max_tokens) {
        (Message::Assistant(reply), Some(window), Some(max_tokens)) => {
            !reply
                .content
                .iter()
                .any(|part| matches!(part, frank_types::AssistantContent::ToolCall(_)))
                && length_fills_window(reply.stop_reason, &reply.usage, window, max_tokens, percent)
        }
        _ => false,
    }
}

/// Whether the body of a provider error names a context overflow and not an exhausted quota.
fn overflow_body(text: &str) -> bool {
    let body = match text.strip_prefix("model '") {
        Some(rest) if rest.contains("(HTTP ") => {
            rest.split_once("): ").map_or(text, |(_, body)| body)
        }
        _ => text,
    };
    is_context_overflow(body) && !quota_exceeded(body)
}
