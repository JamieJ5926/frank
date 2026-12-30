//! Reply streaming for the scripted provider: text, thinking and tool-call deltas, cancellation cuts,
//! and the chunking that splits blocks into the bytes each delta carries.

use std::time::Duration;

use frank_types::{AssistantContent, AssistantMessage, AssistantMessageEvent, StopReason};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Bytes per `TextDelta`, `ThinkingDelta` or `ToolcallDelta`: a text block's text, a thinking block's
/// thinking and a tool call's arguments arrive in chunks of this size.
const STREAM_CHUNK: usize = 160;
/// How long the stream waits between two chunks of one tool call's arguments, so a client sees the
/// call arrive rather than appearing whole.
const ARGUMENT_PAUSE: Duration = Duration::from_millis(40);

/// Emits the reply the way a provider streams it: `Start` seeded with an empty reply, then each text
/// block as `TextStart`, a `TextDelta` per chunk and `TextEnd`, and each thinking block as
/// `ThinkingStart`, a `ThinkingDelta` per chunk and `ThinkingEnd`. A tool call's arguments arrive in
/// chunks between its start and end events, with a pause between chunks, so a client can draw the call while it is still being written. When `cancel`
/// fires during a text block (a stream rule matched it), the stream stops after the chunk in flight
/// and returns the reply cut there, `Aborted`, as a provider's cancelled stream ends. `None` means
/// every block was sent.
pub(super) async fn stream_blocks(
    reply: &AssistantMessage,
    cancel: &CancellationToken,
    delta_pause: Duration,
    on_event: &mut dyn FnMut(AssistantMessageEvent),
) -> Option<AssistantMessage> {
    let mut partial = reply.clone();
    partial.content.clear();
    partial.stop_reason = StopReason::Pending;
    on_event(AssistantMessageEvent::Start { partial });
    for (content_index, block) in reply.content.iter().enumerate() {
        match block {
            AssistantContent::Text(text) => {
                on_event(AssistantMessageEvent::TextStart { content_index });
                let mut sent = 0;
                for chunk in chunks(&text.text) {
                    sent += chunk.len();
                    on_event(AssistantMessageEvent::TextDelta {
                        content_index,
                        delta: chunk.to_owned(),
                    });
                    if cancel.is_cancelled() {
                        return Some(cut_reply(reply, content_index, sent));
                    }
                    wait_between_deltas(delta_pause).await;
                }
                on_event(AssistantMessageEvent::TextEnd {
                    content_index,
                    content: text.text.clone(),
                });
            }
            AssistantContent::Thinking(thinking) => {
                on_event(AssistantMessageEvent::ThinkingStart { content_index });
                for chunk in chunks(&thinking.thinking) {
                    on_event(AssistantMessageEvent::ThinkingDelta {
                        content_index,
                        delta: chunk.to_owned(),
                        note: false,
                    });
                    wait_between_deltas(delta_pause).await;
                }
                on_event(AssistantMessageEvent::ThinkingEnd {
                    content_index,
                    content: thinking.thinking.clone(),
                });
            }
            AssistantContent::ToolCall(tool_call) => {
                on_event(AssistantMessageEvent::ToolcallStart {
                    content_index,
                    name: tool_call.name.clone(),
                    id: (!tool_call.id.is_empty()).then(|| tool_call.id.clone()),
                });
                let arguments = Value::Object(tool_call.arguments.clone()).to_string();
                for chunk in chunks(&arguments) {
                    tokio::time::sleep(ARGUMENT_PAUSE).await;
                    on_event(AssistantMessageEvent::ToolcallDelta {
                        content_index,
                        delta: chunk.to_owned(),
                    });
                }
                on_event(AssistantMessageEvent::ToolcallEnd {
                    content_index,
                    tool_call: (**tool_call).clone(),
                });
            }
        }
    }
    None
}

/// The wait after a text or thinking delta. A provider's stream waits on the network between chunks,
/// so the daemon's panel tick runs between them. Without this await a whole reply is one poll, and
/// the panel's rows for the lane are not rebuilt until the reply ends. A scripted stream that never
/// yields is not a stream. FRANK_SCRIPTED_DELTA_PAUSE_MS adds a wait per delta so a scratch run can
/// watch the reply grow.
async fn wait_between_deltas(delta_pause: Duration) {
    if delta_pause.is_zero() {
        tokio::task::yield_now().await;
    } else {
        tokio::time::sleep(delta_pause).await;
    }
}

/// `reply` cut after `sent` bytes of its text block `content_index`, ended `Aborted` as a provider's
/// stream ends when it is cancelled.
fn cut_reply(reply: &AssistantMessage, content_index: usize, sent: usize) -> AssistantMessage {
    let mut cut = reply.clone();
    cut.content.truncate(content_index + 1);
    if let Some(AssistantContent::Text(text)) = cut.content.last_mut() {
        text.text.truncate(sent);
    }
    cut.stop_reason = StopReason::Aborted;
    cut.error_message = Some("request aborted".to_owned());
    cut
}

/// `text` in `STREAM_CHUNK`-byte slices cut on character boundaries.
fn chunks(text: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + STREAM_CHUNK).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(&text[start..end]);
        start = end;
    }
    chunks
}
