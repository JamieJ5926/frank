//! Message transforms a request runs before it is converted to the wire: images become
//! placeholders for a text-only model, another model's thinking and tool-call signatures are
//! dropped, errored and aborted replies are skipped, and each tool call that got no result gets a
//! synthetic one.
//!
//! Same-model thinking of a finished turn is replayed while the system prompt, the tool list, the
//! text of every earlier tool result and the earlier thinking sent with them are what they were
//! when it was generated (`replay_key`), so a finished turn does not break the prompt cache. A
//! changed tool list, a pruned earlier tool result or dropped earlier thinking, the cases a
//! provider refuses with HTTP 400, still drop it.
//!
//! Tool-call ids are not normalized. Pipe-separated ids come from the Responses API, which M1 does
//! not speak.

use std::borrow::Cow;
use std::collections::HashSet;

use frank_types::{
    AssistantContent, AssistantMessage, Context, Fnv1a64, InputModality, Message, Model,
    TextContent, ToolResultMessage, UserContent, UserMessageContent, now_ms, prompt_fingerprint,
};

const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";

/// The `AssistantMessage::replay_key` of a reply generated from `context`: what its signed thinking
/// was bound to, as `{env}:{hash}`. `env` is the `prompt_fingerprint` of the system prompt and tool
/// definitions, and `hash` is `walk_replies` over every message. Take it from the context the
/// request was sent with.
pub fn replay_key(context: &Context) -> String {
    let env = environment(context);
    let turn_start = turn_start(&context.messages);
    let hash = walk_replies(context, &context.messages, &env, turn_start, |_| {});
    format!("{env}:{:016x}", hash.finish())
}

fn environment(context: &Context) -> String {
    prompt_fingerprint(
        context.system_prompt.as_deref().unwrap_or(""),
        context.tools.iter().flatten(),
    )
}

/// Walks `messages`, a front of `context.messages`, and tells `visit` for each one whether it is a
/// reply whose thinking is still bound: one of the current turn, or an earlier one whose
/// `replay_key` matches. Returns the hash of what the request sends of them: the id and text of each
/// tool result, and the signature (the text, if unsigned) of each thinking block of a bound reply at
/// or above `Context::thinking_floor`. Images are left out: the image placeholders and the image
/// strip handle their own rewrites.
///
/// A key's `env` is compared with that of the first stamped reply of the current turn, or with
/// `current_env` when the turn has none, so a tool list that grows mid-turn does not change which
/// finished turns are replayed.
fn walk_replies(
    context: &Context,
    messages: &[Message],
    current_env: &str,
    turn_start: usize,
    mut visit: impl FnMut(bool),
) -> Fnv1a64 {
    let reference_env = context.messages[turn_start..]
        .iter()
        .find_map(|message| match message {
            Message::Assistant(reply) => reply.replay_key.as_deref()?.split_once(':'),
            _ => None,
        })
        .map_or(current_env, |(env, _)| env);
    let mut hash = Fnv1a64::new();
    for (index, message) in messages.iter().enumerate() {
        let bound = match message {
            Message::Assistant(reply) => {
                index >= turn_start
                    || reply
                        .replay_key
                        .as_deref()
                        .and_then(|key| key.split_once(':'))
                        .is_some_and(|(env, digest)| {
                            env == reference_env
                                && u64::from_str_radix(digest, 16) == Ok(hash.finish())
                        })
            }
            Message::ToolResult(_) | Message::System(_) | Message::User(_) | Message::Custom(_) => {
                false
            }
        };
        hash_message(&mut hash, message, index, bound, context.thinking_floor);
        visit(bound);
    }
    hash
}

/// Folds one message of a transcript into the hash its replay keys bind: the id and text of a tool
/// result, and the signature of each thinking block of a bound reply at or above `thinking_floor`.
/// `index` is the message's position in the transcript, `bound` whether its reply is bound.
fn hash_message(
    hash: &mut Fnv1a64,
    message: &Message,
    index: usize,
    bound: bool,
    thinking_floor: usize,
) {
    match message {
        Message::ToolResult(result) => {
            hash.field(result.tool_call_id.as_bytes());
            for block in &result.content {
                if let UserContent::Text(text) = block {
                    hash.field(text.text.as_bytes());
                }
            }
        }
        Message::Assistant(reply) => {
            // Errored and aborted replies are never sent.
            let sent = bound
                && index >= thinking_floor
                && !matches!(
                    reply.stop_reason,
                    frank_types::StopReason::Error | frank_types::StopReason::Aborted
                );
            if sent {
                for block in &reply.content {
                    if let AssistantContent::Thinking(thinking) = block {
                        hash.field(
                            thinking
                                .thinking_signature
                                .as_ref()
                                .unwrap_or(&thinking.thinking)
                                .as_bytes(),
                        );
                    }
                }
            }
        }
        Message::System(_) | Message::User(_) | Message::Custom(_) => {}
    }
}

/// Stamps every assistant message of `context` with the `replay_key` it would have if it had been
/// generated from the messages before it, with all earlier replies bound. For a context rebuilt from
/// a client's wire history, where the client already dropped what it may not replay.
pub fn bind_replies(context: &mut Context) {
    let env = environment(context);
    let thinking_floor = context.thinking_floor;
    let mut hash = Fnv1a64::new();
    for (index, message) in context.messages.iter_mut().enumerate() {
        if let Message::Assistant(reply) = message {
            reply.replay_key = Some(format!("{env}:{:016x}", hash.finish()));
        }
        hash_message(&mut hash, message, index, true, thinking_floor);
    }
}

/// For each message before `turn_start`, whether it is a reply whose thinking is still bound. Empty
/// when no such reply carries a key, so nothing is hashed then.
fn unchanged_replies(context: &Context, turn_start: usize) -> Vec<bool> {
    let earlier = &context.messages[..turn_start];
    let stamped = |message: &Message| matches!(message, Message::Assistant(reply) if reply.replay_key.is_some());
    if !earlier.iter().any(stamped) {
        return Vec::new();
    }
    let mut unchanged = Vec::with_capacity(earlier.len());
    walk_replies(
        context,
        earlier,
        &environment(context),
        turn_start,
        |bound| unchanged.push(bound),
    );
    unchanged
}

/// Returns the transcript of `context` as it is sent to `model`. Borrows its messages when no rule
/// rewrites them. `Context::thinking_floor` bounds which signed thinking may be replayed.
pub fn transform_messages<'a>(context: &'a Context, model: &Model) -> Cow<'a, [Message]> {
    let messages = context.messages.as_slice();
    let thinking_floor = context.thinking_floor;
    let turn_start = turn_start(messages);
    let unchanged = unchanged_replies(context, turn_start);
    // Whether the thinking of the reply at `index` still matches what it was bound to.
    let bound =
        |index: usize| index >= turn_start || unchanged.get(index).copied().unwrap_or(false);
    if !rewrite_needed(messages, model, thinking_floor, bound) {
        return Cow::Borrowed(messages);
    }
    let mut messages = messages.to_vec();
    if !model.input.contains(&InputModality::Image) {
        for message in &mut messages {
            match message {
                Message::User(user) => replace_user_images(&mut user.content),
                Message::Custom(custom) => replace_user_images(&mut custom.content),
                Message::ToolResult(result) => {
                    result.content =
                        replace_images(&result.content, NON_VISION_TOOL_IMAGE_PLACEHOLDER);
                }
                Message::System(_) | Message::Assistant(_) => {}
            }
        }
    }

    for (index, message) in messages.iter_mut().enumerate() {
        if let Message::Assistant(assistant) = message {
            let same_model = is_same_model(assistant, model);
            let bound = bound(index);
            let stale = index < thinking_floor;
            assistant.content = std::mem::take(&mut assistant.content)
                .into_iter()
                .filter_map(|block| transform_block(block, same_model, bound, stale))
                .collect();
        }
    }

    Cow::Owned(close_orphaned_tool_calls(messages))
}

/// Whether `transform_messages` changes `messages`. False only when its owned result would equal
/// the input.
fn rewrite_needed(
    messages: &[Message],
    model: &Model,
    thinking_floor: usize,
    bound: impl Fn(usize) -> bool,
) -> bool {
    let drops_images = !model.input.contains(&InputModality::Image);
    // Tool calls of the last assistant reply, and the ids of those no ToolResult has answered yet.
    let mut calls = false;
    let mut open: Vec<&str> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::User(user) => {
                if drops_images && user_has_image(&user.content) {
                    return true;
                }
                if !open.is_empty() {
                    return true;
                }
                calls = false;
            }
            Message::Custom(custom) => {
                if drops_images && user_has_image(&custom.content) {
                    return true;
                }
                if !open.is_empty() {
                    return true;
                }
                calls = false;
            }
            Message::ToolResult(result) => {
                if drops_images && result.content.iter().any(is_image) {
                    return true;
                }
                open.retain(|id| *id != result.tool_call_id.as_str());
            }
            Message::System(_) => {
                if calls {
                    return true;
                }
            }
            Message::Assistant(assistant) => {
                if !open.is_empty()
                    || matches!(
                        assistant.stop_reason,
                        frank_types::StopReason::Error | frank_types::StopReason::Aborted
                    )
                {
                    return true;
                }
                let same_model = is_same_model(assistant, model);
                let bound = bound(index);
                let stale = index < thinking_floor;
                open.clear();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Thinking(thinking) => {
                            // Opaque blocks replay as they are, whatever their text.
                            let opaque = thinking.redacted == Some(true)
                                || thinking.thinking_signature.is_some();
                            if !same_model
                                || !bound
                                || (opaque && stale)
                                || (!opaque && thinking.thinking.trim().is_empty())
                            {
                                return true;
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            if !same_model && call.thought_signature.is_some() {
                                return true;
                            }
                            open.push(call.id.as_str());
                        }
                        AssistantContent::Text(_) => {}
                    }
                }
                calls = !open.is_empty();
            }
        }
    }
    !open.is_empty()
}

fn user_has_image(content: &UserMessageContent) -> bool {
    matches!(content, UserMessageContent::Blocks(blocks) if blocks.iter().any(is_image))
}

fn is_image(content: &UserContent) -> bool {
    matches!(content, UserContent::Image(_))
}

fn replace_user_images(content: &mut UserMessageContent) {
    if let UserMessageContent::Blocks(blocks) = content {
        *content =
            UserMessageContent::Blocks(replace_images(blocks, NON_VISION_USER_IMAGE_PLACEHOLDER));
    }
}

/// Replaces each image with one placeholder. Consecutive images share a placeholder.
fn replace_images(content: &[UserContent], placeholder: &str) -> Vec<UserContent> {
    let mut result = Vec::with_capacity(content.len());
    let mut previous_was_placeholder = false;
    for block in content {
        match block {
            UserContent::Image(_) => {
                if !previous_was_placeholder {
                    result.push(UserContent::Text(TextContent {
                        text: placeholder.to_owned(),
                    }));
                }
                previous_was_placeholder = true;
            }
            UserContent::Text(text) => {
                previous_was_placeholder = text.text == placeholder;
                result.push(block.clone());
            }
        }
    }
    result
}

fn is_same_model(assistant: &AssistantMessage, model: &Model) -> bool {
    assistant.provider == model.provider
        && assistant.api == model.api
        && assistant.model == model.id
}

/// Index of the first message of the turn the request continues: the message after the last
/// assistant reply that calls no tool and is not paused, or 0 when no reply has finished. Only a
/// finished reply ends a turn. User and custom messages do not: the loop injects user reminders between a tool result
/// and the next request, and steers are custom messages, so a tool-use loop would otherwise look
/// like a series of turns. Thinking signatures are bound to the system prompt, the tool list and the
/// earlier messages in force when they were made, so thinking before this turn is replayed only
/// while its reply's `replay_key` still matches (`walk_replies`).
fn turn_start(messages: &[Message]) -> usize {
    messages
        .iter()
        .rposition(|message| match message {
            Message::Assistant(assistant) => {
                assistant.stop_reason != frank_types::StopReason::Pause
                    && !assistant
                        .content
                        .iter()
                        .any(|block| matches!(block, AssistantContent::ToolCall(_)))
            }
            _ => false,
        })
        .map_or(0, |index| index + 1)
}

/// Keeps the same model's thinking while it is `bound`: in the current turn, or in an earlier turn
/// whose tool list, system prompt, earlier tool results and earlier sent thinking are unchanged. Unbound same-model
/// thinking is dropped, as is empty unsigned thinking. Another model's thinking is dropped: sent as
/// plain text it is private reasoning the provider refuses as a duplicated model output. A tool
/// call's thought signature is dropped for another model.
///
/// `stale` is true for a message index below the request's `thinking_floor`: its signed and redacted
/// blocks were minted under a prefix the request no longer sends, and the API refuses them with HTTP
/// 400, so they go. Unsigned thinking of a stale message stays: it replays as text, which carries no
/// signature to check.
fn transform_block(
    block: AssistantContent,
    same_model: bool,
    bound: bool,
    stale: bool,
) -> Option<AssistantContent> {
    match block {
        AssistantContent::Thinking(thinking) => {
            if !same_model {
                return None;
            }
            if !bound {
                return None;
            }
            if stale && thinking.thinking_signature.is_some() {
                return None;
            }
            if thinking.redacted == Some(true) {
                return (!stale).then_some(AssistantContent::Thinking(thinking));
            }
            if thinking.thinking_signature.is_none() && thinking.thinking.trim().is_empty() {
                return None;
            }
            Some(AssistantContent::Thinking(thinking))
        }
        AssistantContent::ToolCall(mut call) => {
            if !same_model {
                call.thought_signature = None;
            }
            Some(AssistantContent::ToolCall(call))
        }
        text @ AssistantContent::Text(_) => Some(text),
    }
}

/// Skips errored and aborted replies, and gives every tool call that got no result a synthetic
/// one. A system message that lands between a tool call and its results waits until they are
/// closed, so it never sits inside a tool exchange.
fn close_orphaned_tool_calls(messages: Vec<Message>) -> Vec<Message> {
    let mut result = Vec::with_capacity(messages.len());
    let mut pending: Vec<(String, String)> = Vec::new();
    let mut answered: HashSet<String> = HashSet::new();
    let mut held: Vec<Message> = Vec::new();

    for message in messages {
        match message {
            Message::Assistant(assistant) => {
                close_pending(&mut result, &mut pending, &mut answered, &mut held);
                if matches!(
                    assistant.stop_reason,
                    frank_types::StopReason::Error | frank_types::StopReason::Aborted
                ) {
                    continue;
                }
                pending = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(call) => {
                            Some((call.id.clone(), call.name.clone()))
                        }
                        AssistantContent::Text(_) | AssistantContent::Thinking(_) => None,
                    })
                    .collect();
                result.push(Message::Assistant(assistant));
            }
            Message::ToolResult(result_message) => {
                answered.insert(result_message.tool_call_id.clone());
                result.push(Message::ToolResult(result_message));
            }
            Message::System(system) => {
                if pending.is_empty() {
                    result.push(Message::System(system));
                } else {
                    held.push(Message::System(system));
                }
            }
            message @ (Message::User(_) | Message::Custom(_)) => {
                close_pending(&mut result, &mut pending, &mut answered, &mut held);
                result.push(message);
            }
        }
    }
    close_pending(&mut result, &mut pending, &mut answered, &mut held);
    result
}

fn close_pending(
    result: &mut Vec<Message>,
    pending: &mut Vec<(String, String)>,
    answered: &mut HashSet<String>,
    held: &mut Vec<Message>,
) {
    for (id, name) in pending.drain(..) {
        if !answered.contains(&id) {
            result.push(Message::ToolResult(ToolResultMessage {
                tool_call_id: id,
                tool_name: name,
                content: vec![UserContent::Text(TextContent {
                    text: "No result provided".to_owned(),
                })],
                details: None,
                is_error: true,
                timestamp: now_ms(),
                duration_ms: None,
            }));
        }
    }
    answered.clear();
    result.append(held);
}
