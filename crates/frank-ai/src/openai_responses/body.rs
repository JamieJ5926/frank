//! Request body and transcript conversion for the openai-responses provider.

use frank_types::{
    AssistantContent, AssistantMessage, Context, Message, Model, ThinkingLevel, UserContent,
    UserMessageContent,
};
use serde::Serialize;
use serde_json::Value;

use crate::cache::{CacheOptions, CacheRetention};
use crate::transform::transform_messages;

/// The request body: the system text goes out as `instructions`, the transcript as `input` items.
#[derive(Serialize)]
pub(super) struct Request<'a> {
    pub(super) model: &'a str,
    /// The system prompt, sent as `instructions`. `None` omits the field.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) instructions: Option<String>,
    pub(super) input: Vec<InputItem>,
    /// The declared tools. `None` (an empty vec) omits the field.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) tools: Vec<WireTool>,
    pub(super) tool_choice: &'static str,
    pub(super) parallel_tool_calls: bool,
    pub(super) store: bool,
    /// The conversation's cache key: present only under the gate in `request_body`, else omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prompt_cache_key: Option<String>,
    pub(super) stream: bool,
    /// Sent only for a reasoning row whose thinking level is not `off`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning: Option<WireReasoning<'a>>,
}

#[derive(Serialize)]
pub(super) struct WireReasoning<'a> {
    pub(super) effort: String,
    /// The reasoning summary requested. Only ChatGPT-provider models ask for one;
    /// `None` omits the field, so other responses endpoints are unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) summary: Option<&'a str>,
}

#[derive(Serialize)]
pub(super) struct WireTool {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) name: String,
    pub(super) description: String,
    pub(super) parameters: Value,
    pub(super) strict: bool,
}

/// One `input` item: a message, a function call the model made, or a function call's output.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum InputItem {
    Message {
        role: &'static str,
        content: Vec<InputPart>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: String,
    },
}

/// One content part of a message item.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum InputPart {
    InputText {
        text: String,
    },
    OutputText {
        text: String,
    },
    InputImage {
        image_url: String,
    },
}

/// The request body for one turn.
pub(super) fn request_body<'a>(
    model: &'a Model,
    context: &Context,
    level: ThinkingLevel,
    cache: CacheOptions,
) -> Request<'a> {
    let tools: Vec<WireTool> = context
        .tools
        .iter()
        .flatten()
        .map(|tool| WireTool {
            kind: "function",
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
            strict: false,
        })
        .collect();
    let (instructions, input) = wire_input(model, context);
    Request {
        model: &model.id,
        instructions,
        input,
        tools,
        tool_choice: "auto",
        parallel_tool_calls: true,
        store: false,
        prompt_cache_key: conversation_key(model, cache, context),
        stream: true,
        reasoning: reasoning_effort(model, level).map(|effort| WireReasoning {
            effort: effort.to_owned(),
            summary: (model.provider == "chatgpt").then_some("auto"),
        }),
    }
}

/// The `prompt_cache_key` one conversation sends, or `None` when it sends none: the key exists
/// only when the chat carries a conversation digest, the retention is not `none`, the row is a
/// ChatGPT row, and the row does not opt out with `supportsPromptCacheKey = false`. Unset on a
/// ChatGPT row sends it, as the shipped rows do.
fn conversation_key(model: &Model, cache: CacheOptions, context: &Context) -> Option<String> {
    let digest = context.conversation_key?;
    if cache.retention == Some(CacheRetention::None) {
        return None;
    }
    if model.provider != "chatgpt" || model.supports_prompt_cache_key == Some(false) {
        return None;
    }
    Some(format!("{digest:016x}"))
}

/// The reasoning effort a level asks for: the row's `thinkingLevelMap` entry, where an empty one
/// sends no `reasoning` field. A row with no map gets the openai-completions default ladder.
fn reasoning_effort(model: &Model, level: ThinkingLevel) -> Option<&str> {
    if !model.reasoning {
        return None;
    }
    if let Some(map) = &model.thinking_level_map {
        return map.get(level.name()).map(String::as_str).filter(|effort| !effort.is_empty());
    }
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Minimal => Some("minimal"),
        ThinkingLevel::Low => Some("low"),
        ThinkingLevel::Medium => Some("medium"),
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => Some("high"),
    }
}

/// Converts the transcript to input items, after the request transforms. The system prompt and any
/// system messages join into the `instructions` text; thinking blocks are not replayed.
fn wire_input(model: &Model, context: &Context) -> (Option<String>, Vec<InputItem>) {
    let mut system: Vec<&str> = context
        .system_prompt
        .as_deref()
        .filter(|prompt| !prompt.is_empty())
        .into_iter()
        .collect();
    let transcript = transform_messages(context, model);
    let mut input = Vec::new();
    for message in transcript.iter() {
        match message {
            Message::System(system_message) => {
                if !system_message.content.is_empty() {
                    system.push(system_message.content.as_str());
                }
            }
            Message::User(user) => {
                if let Some(item) = user_item(&user.content) {
                    input.push(item);
                }
            }
            Message::Custom(custom) => {
                if let Some(item) = user_item(&custom.content) {
                    input.push(item);
                }
            }
            Message::Assistant(assistant) => input.extend(assistant_items(assistant)),
            Message::ToolResult(result) => {
                input.push(InputItem::FunctionCallOutput {
                    call_id: result.tool_call_id.clone(),
                    output: tool_text(&result.content),
                });
                // A result's images follow it as a user item, as the chat-completions body sends them.
                let images: Vec<InputPart> = result.content.iter().filter_map(image_part).collect();
                if !images.is_empty() {
                    let mut parts = vec![InputPart::InputText {
                        text: "Attached image(s) from tool result:".to_owned(),
                    }];
                    parts.extend(images);
                    input.push(InputItem::Message {
                        role: "user",
                        content: parts,
                    });
                }
            }
        }
    }
    let instructions = (!system.is_empty()).then(|| system.join("\n\n"));
    (instructions, input)
}

/// A user message's items in block order: its text parts as `input_text`, its images as
/// `input_image` with the image as a data URL.
fn user_item(content: &UserMessageContent) -> Option<InputItem> {
    let parts: Vec<InputPart> = match content {
        UserMessageContent::Text(text) => vec![InputPart::InputText { text: text.clone() }],
        UserMessageContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                UserContent::Text(text) if !text.text.is_empty() => Some(InputPart::InputText {
                    text: text.text.clone(),
                }),
                UserContent::Text(_) => None,
                UserContent::Image(_) => image_part(block),
            })
            .collect(),
    };
    (!parts.is_empty()).then(|| InputItem::Message {
        role: "user",
        content: parts,
    })
}

/// An image block as an `input_image` part: a data URL of its base64 bytes.
fn image_part(block: &UserContent) -> Option<InputPart> {
    match block {
        UserContent::Image(image) => Some(InputPart::InputImage {
            image_url: format!("data:{};base64,{}", image.mime_type, image.data),
        }),
        UserContent::Text(_) => None,
    }
}

/// An assistant message's items, in block order: each text block as an `output_text` message and
/// each tool call as a function call. Thinking blocks are dropped.
fn assistant_items(message: &AssistantMessage) -> Vec<InputItem> {
    let mut items = Vec::new();
    for block in &message.content {
        match block {
            AssistantContent::Text(text) if !text.text.trim().is_empty() => {
                items.push(InputItem::Message {
                    role: "assistant",
                    content: vec![InputPart::OutputText {
                        text: text.text.clone(),
                    }],
                });
            }
            AssistantContent::ToolCall(call) => items.push(InputItem::FunctionCall {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: Value::Object(call.arguments.clone()).to_string(),
            }),
            AssistantContent::Text(_) | AssistantContent::Thinking(_) => {}
        }
    }
    items
}

/// A tool result's text, joined with newlines. A result with no text says so.
fn tool_text(content: &[UserContent]) -> String {
    let text = content
        .iter()
        .filter_map(|block| match block {
            UserContent::Text(text) => Some(text.text.as_str()),
            UserContent::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !text.is_empty() {
        return text;
    }
    if content
        .iter()
        .any(|block| matches!(block, UserContent::Image(_)))
    {
        "(see attached image)".to_owned()
    } else {
        "(no tool output)".to_owned()
    }
}
