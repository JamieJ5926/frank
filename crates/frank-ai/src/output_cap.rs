//! The output cap one request asks for: the row's `maxTokens`, lowered when the prompt leaves less
//! room than that in the model's window. A provider refuses a request whose prompt plus cap pass
//! the window, although a shorter reply would fit.
//!
//! The prompt is counted as compaction counts it (`estimate_context_tokens` in `frank-session`):
//! the newest reply's own usage, plus text at four bytes a token for the messages after it. The
//! usage is the provider's count, so only the tail is guessed. A context with no such reply is
//! guessed whole, and dense text runs near 2.3 bytes a token (`promptBytesPerToken` in `app.toml`),
//! so that guess can be little more than half the real count. A low guess sends a cap the provider
//! may still refuse, as it did before this module; a high one would cut replies that fit, so the
//! guess stays on the low side.
//!
//! The cap is not part of any cached prefix or cache key, so lowering it alone keeps the cache.

use frank_types::{
    AssistantMessage, Context, Message, Model, StopReason, UserContent, UserMessageContent,
    estimate_value_bytes,
};
use serde_json::Value;

/// Tokens left free between the prompt, the cap and the window.
const SPARE_TOKENS: u64 = 64;
/// A cap is never lowered below this: a shorter reply is of no use, and the provider's own
/// overflow error starts a compaction.
const MIN_LOWERED_CAP: u64 = 1024;
/// `charsPerToken` in `app.toml`'s `[compaction]`.
const BYTES_PER_TOKEN: u64 = 4;
/// `imageChars` over `charsPerToken` in the same table.
const IMAGE_TOKENS: u64 = 1200;

/// The output cap for a request that sends `context` to `model`. `None` when the row states no
/// cap. The row's own cap when it states no window, or when the prompt and the cap fit in it.
pub fn for_request(model: &Model, context: &Context) -> Option<u32> {
    let cap = model.max_tokens?;
    let Some(window) = model.context_window.filter(|window| *window > 0) else {
        return Some(cap);
    };
    let window = u64::from(window);
    let prompt = prompt_tokens(context);
    if prompt.saturating_add(u64::from(cap)) <= window {
        return Some(cap);
    }
    let room = window
        .saturating_sub(prompt.saturating_add(SPARE_TOKENS))
        .max(MIN_LOWERED_CAP);
    Some(u32::try_from(room).map_or(cap, |room| cap.min(room)))
}

fn prompt_tokens(context: &Context) -> u64 {
    // A reply below the floor was generated before a compaction or a new system prompt, so its
    // usage counts a prompt this request does not send.
    let counted = context
        .messages
        .iter()
        .enumerate()
        .skip(context.thinking_floor)
        .rev()
        .find_map(|(index, message)| match message {
            Message::Assistant(reply) => used_tokens(reply).map(|tokens| (index, tokens)),
            _ => None,
        });
    let (from, base) = match counted {
        Some((index, tokens)) => (index + 1, tokens),
        None => (0, fixed_tokens(context)),
    };
    let tail: u64 = context.messages[from..].iter().map(message_tokens).sum();
    base.saturating_add(tail)
}

/// The context a reply's usage counts, its own output included. `None` when it reports none.
fn used_tokens(reply: &AssistantMessage) -> Option<u64> {
    if is_unsent(reply) {
        return None;
    }
    let usage = &reply.usage;
    let parts = [usage.input, usage.output, usage.cache_read, usage.cache_write];
    usage
        .total_tokens
        .filter(|total| *total > 0)
        .or_else(|| Some(parts.into_iter().flatten().sum()))
        .filter(|total| *total > 0)
}

/// Whether the message transform leaves this reply out of the request.
fn is_unsent(reply: &AssistantMessage) -> bool {
    matches!(reply.stop_reason, StopReason::Aborted | StopReason::Error)
}

fn fixed_tokens(context: &Context) -> u64 {
    let prompt = context.system_prompt.as_deref().map_or(0, str::len) as u64;
    let tools: u64 = context
        .tools
        .iter()
        .flatten()
        .map(|tool| {
            (tool.name.len() + tool.description.len()) as u64
                + estimate_value_bytes(&tool.parameters)
        })
        .sum();
    (prompt + tools).div_ceil(BYTES_PER_TOKEN)
}

/// One message's text at `BYTES_PER_TOKEN`. An image counts as `IMAGE_TOKENS`, not as its base64
/// text, and `details` count nothing, because no request carries them.
fn message_tokens(message: &Message) -> u64 {
    let (blocks, details): (&[UserContent], Option<&Value>) = match message {
        Message::Assistant(reply) if is_unsent(reply) => return 0,
        Message::System(_) | Message::Assistant(_) => (&[], None),
        Message::User(user) => (content_blocks(&user.content), None),
        Message::Custom(custom) => (content_blocks(&custom.content), custom.details.as_ref()),
        Message::ToolResult(result) => (result.content.as_slice(), result.details.as_ref()),
    };
    let images = blocks
        .iter()
        .filter(|block| matches!(block, UserContent::Image(_)))
        .count() as u64;
    let text = message.estimate_bytes()
        - message.image_bytes()
        - details.map_or(0, estimate_value_bytes);
    text.div_ceil(BYTES_PER_TOKEN) + images * IMAGE_TOKENS
}

fn content_blocks(content: &UserMessageContent) -> &[UserContent] {
    match content {
        UserMessageContent::Text(_) => &[],
        UserMessageContent::Blocks(blocks) => blocks,
    }
}
