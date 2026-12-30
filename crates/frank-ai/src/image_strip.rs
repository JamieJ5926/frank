//! A provider that refuses a request because of an image in it, or as too large while it holds
//! images, gets one more send with the images replaced by a text marker. Without it the image stays
//! in history and every later turn fails the same way. The saved history is never changed: only the
//! request's own copy is edited, so another model still gets the image.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use anyhow::Result;
use frank_types::{
    AssistantMessage, AssistantMessageEvent, Context, FailureCode, ImageContent, InputModality,
    Ledger, Message, ModelKey, StopReason, TextContent, ThinkingLevel, UserContent,
    UserMessageContent, now_ms,
};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::provider::{BoxFuture, Endpoint, Provider};
use crate::retry::ProviderError;
use crate::stream::StreamOptions;

/// Lowercase wording of an HTTP 400 that refuses an image.
const IMAGE_REFUSALS: &[&str] = &[
    "invalid_image",
    "image_parse_error",
    "could not process image",
    ".image.source",
    "image exceeds",
    "image dimensions exceed",
    "invalid image",
    "unsupported image",
];

const REFUSED_MARKER: &str =
    "[image removed: the provider refused the request because of an image in it]";
const TOO_LARGE_MARKER: &str = "[image removed: the request was too large for the provider]";

/// Per model, each image occurrence a resend succeeded without, so later requests do not pay the
/// refused send again. The same bytes pasted or read again are a new occurrence and are sent.
type Memo = HashMap<ModelKey, HashMap<[u8; 32], Removed>>;

/// How an occurrence was taken out: the marker in its place, and when the send without it began.
#[derive(Clone, Copy)]
struct Removed {
    marker: &'static str,
    since: u64,
}

static MEMO: LazyLock<Mutex<Memo>> = LazyLock::new(Mutex::default);

/// The wrapped provider, resending once without images the provider will not take.
pub(crate) struct ImageStrip<'p>(pub &'p dyn Provider);

impl Provider for ImageStrip<'_> {
    fn stream<'a>(
        &'a self,
        endpoint: Endpoint<'a>,
        options: StreamOptions,
        context: &'a Context,
        level: ThinkingLevel,
        cancel: &'a CancellationToken,
        ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>> {
        Box::pin(async move {
            // A text-only row never sends an image: the transform has already replaced them all.
            let takes_images = endpoint.row.model.input.contains(&InputModality::Image);
            if !takes_images || images(&context.messages).next().is_none() {
                return self
                    .0
                    .stream(endpoint, options, context, level, cancel, ledger, on_event)
                    .await;
            }

            let model = endpoint.row.model.key();
            let sent = without_memoised(context, &model);
            let mut started = false;
            let mut content = false;
            let first = {
                let mut forward = |event: AssistantMessageEvent| {
                    if matches!(event, AssistantMessageEvent::Start { .. }) {
                        started = true;
                    } else {
                        content = true;
                    }
                    on_event(event);
                };
                self.0
                    .stream(
                        endpoint,
                        options,
                        &sent,
                        level,
                        cancel,
                        ledger,
                        &mut forward,
                    )
                    .await
            };
            let error = match first {
                Err(error) if !content && !cancel.is_cancelled() => error,
                other => return other,
            };
            let Some((mut remaining, marker)) = refusal(&error, &sent.messages) else {
                return Err(error);
            };

            let mut stripped = sent.into_owned();
            let removed = replace_images(&mut stripped.messages, |_, _| {
                let replace = remaining > 0;
                remaining = remaining.saturating_sub(1);
                replace.then_some(marker)
            });

            // A provider refuses a signed thinking block when anything before it changed.
            stripped.thinking_floor = stripped.thinking_floor.max(stripped.messages.len());
            let since = now_ms();

            let mut forward = |event: AssistantMessageEvent| {
                if !(started && matches!(event, AssistantMessageEvent::Start { .. })) {
                    on_event(event);
                }
            };
            let second = self
                .0
                .stream(
                    endpoint,
                    options,
                    &stripped,
                    level,
                    cancel,
                    ledger,
                    &mut forward,
                )
                .await;
            if let Ok(message) = &second
                && !matches!(message.stop_reason, StopReason::Error | StopReason::Aborted)
            {
                memo().entry(model).or_default().extend(
                    removed
                        .into_iter()
                        .map(|key| (key, Removed { marker, since })),
                );
            }
            second
        })
    }
}

/// How many of the request's images to replace after `error`, oldest first, and the marker that
/// says why. `None` for a failure that is not about images or size, or when there is no image to
/// replace.
fn refusal(error: &anyhow::Error, messages: &[Message]) -> Option<(usize, &'static str)> {
    let sizes = || images(messages).map(|(_, image)| image.data.len());
    let count = sizes().count();
    if count == 0 {
        return None;
    }
    let error = error.downcast_ref::<ProviderError>()?;
    let message = error.message.to_ascii_lowercase();
    if matches!(
        error.code,
        FailureCode::Rejected | FailureCode::UnsupportedRequest
    ) && IMAGE_REFUSALS
        .iter()
        .any(|wording| message.contains(wording))
    {
        return Some((count, REFUSED_MARKER));
    }
    if error.code == FailureCode::ContextWindowExceeded
        && (message.contains("(http 413") || message.contains("request_too_large"))
    {
        // Neither a 413 nor a model row states a byte limit, so the budget comes from the refused
        // request: half of its image bytes. The newest image survives when there are two or more.
        let mut left: usize = sizes().sum();
        let budget = left / 2;
        let oldest = sizes()
            .take(count - 1)
            .take_while(|size| {
                let over = left > budget;
                left -= size;
                over
            })
            .count();
        // A lone image is all there is to remove.
        return Some((oldest.max(1), TOO_LARGE_MARKER));
    }
    None
}

/// The request with every image this model has already refused replaced by its marker.
fn without_memoised<'c>(context: &'c Context, model: &ModelKey) -> Cow<'c, Context> {
    let memo = memo();
    let Some(known) = memo.get(model) else {
        return Cow::Borrowed(context);
    };
    let removed: Vec<Option<Removed>> = images(&context.messages)
        .map(|(timestamp, image)| known.get(&occurrence(timestamp, image)).copied())
        .collect();
    let Some(since) = removed.iter().flatten().map(|removed| removed.since).max() else {
        return Cow::Borrowed(context);
    };
    let mut context = context.clone();
    let mut removed = removed.into_iter();
    replace_images(&mut context.messages, |_, _| {
        removed.next().flatten().map(|removed| removed.marker)
    });
    // Replies from before the removal were signed over the image. Later ones were signed without
    // it and keep their thinking.
    let signed_over = context.messages.iter().rposition(
        |message| matches!(message, Message::Assistant(reply) if reply.timestamp < since),
    );
    if let Some(last) = signed_over {
        context.thinking_floor = context.thinking_floor.max(last + 1);
    }
    Cow::Owned(context)
}

fn memo() -> MutexGuard<'static, Memo> {
    MEMO.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The identity of one image in one message.
fn occurrence(timestamp: u64, image: &ImageContent) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(timestamp.to_le_bytes());
    hasher.update(image.mime_type.as_bytes());
    hasher.update([0]);
    hasher.update(image.data.as_bytes());
    hasher.finalize().into()
}

/// The request's images in message order, each with its message's timestamp.
fn images(messages: &[Message]) -> impl Iterator<Item = (u64, &ImageContent)> {
    messages.iter().flat_map(|message| {
        let (timestamp, content): (u64, &[UserContent]) = match message {
            Message::User(user) => (user.timestamp, blocks(&user.content)),
            Message::Custom(custom) => (custom.timestamp, blocks(&custom.content)),
            Message::ToolResult(result) => (result.timestamp, &result.content),
            Message::System(_) | Message::Assistant(_) => (0, &[]),
        };
        content.iter().filter_map(move |block| match block {
            UserContent::Image(image) => Some((timestamp, image)),
            UserContent::Text(_) => None,
        })
    })
}

fn blocks(content: &UserMessageContent) -> &[UserContent] {
    match content {
        UserMessageContent::Blocks(blocks) => blocks,
        UserMessageContent::Text(_) => &[],
    }
}

fn blocks_mut(content: &mut UserMessageContent) -> &mut [UserContent] {
    match content {
        UserMessageContent::Blocks(blocks) => blocks,
        UserMessageContent::Text(_) => &mut [],
    }
}

/// Walks the images in the order of `images`, replaces each one `marker` gives a text for, and
/// returns the occurrences taken out.
fn replace_images(
    messages: &mut [Message],
    mut marker: impl FnMut(u64, &ImageContent) -> Option<&'static str>,
) -> Vec<[u8; 32]> {
    let mut taken = Vec::new();
    for message in messages {
        let (timestamp, content): (u64, &mut [UserContent]) = match message {
            Message::User(user) => (user.timestamp, blocks_mut(&mut user.content)),
            Message::Custom(custom) => (custom.timestamp, blocks_mut(&mut custom.content)),
            Message::ToolResult(result) => (result.timestamp, &mut result.content),
            Message::System(_) | Message::Assistant(_) => continue,
        };
        for block in content {
            let UserContent::Image(image) = block else {
                continue;
            };
            if let Some(text) = marker(timestamp, image) {
                taken.push(occurrence(timestamp, image));
                *block = UserContent::Text(TextContent {
                    text: text.to_owned(),
                });
            }
        }
    }
    taken
}
