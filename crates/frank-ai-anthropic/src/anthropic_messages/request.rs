//! The anthropic-messages request body: the system text, the messages, and the tools.
//!
//! The system text joins the transcript's text blocks. The tool id rule, the image placeholder, merged
//! tool results and thinking replay are applied while the messages are built.

use anyhow::{Result, bail};
use frank_types::{
    AssistantContent, AssistantMessage, Context, ImageContent, JsonObject, Message, Model,
    ThinkingContent, ThinkingLevel, Tool, ToolResultMessage, UserContent, UserMessageContent,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

use super::tool_names;
use frank_ai::cache::{CacheControl, DEFAULT_MAX_BREAKPOINTS};
use frank_ai::output_cap;
use frank_ai::stream::ThinkingBudgets;
use frank_ai::transform::transform_messages;

const IMAGE_ONLY_PLACEHOLDER: &str = "(see attached image)";
const DEFAULT_TOOL_USE_ID_MAX: usize = 64;
const DEFAULT_MIN_OUTPUT_TOKENS: u32 = 1024;
/// The smallest `budget_tokens` Anthropic accepts.
const MIN_THINKING_BUDGET: u32 = 1024;
/// The `display` sent by default.
const THINKING_DISPLAY: &str = "summarized";
/// The `display` that returns text for progress updates only, and the beta it needs. Under it every
/// thinking block with text is a progress update; under `summarized` nothing tells an update from
/// reasoning. https://platform.claude.com/docs/en/build-with-claude/thinking/progress-updates/reference.md
const UPDATES_DISPLAY: &str = "updates";
pub(super) const UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";

#[derive(Serialize)]
pub(super) struct Request<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Thinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig<'a>>,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<SystemBlock>,
    messages: Vec<WireMessage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<WireTool>,
}

/// Extended thinking: `enabled` with a budget for a reasoning row above `off`, `disabled` for a
/// reasoning row at `off`, and `adaptive` for a row with `adaptiveThinking`, at every level.
#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Thinking {
    Enabled {
        budget_tokens: u32,
        display: &'static str,
    },
    Adaptive {
        display: &'static str,
    },
    Disabled,
}

impl Request<'_> {
    /// Whether this request asks for progress updates, so it needs `UPDATES_BETA` and the reply's
    /// thinking text is notes.
    pub(super) fn asks_updates(&self) -> bool {
        matches!(
            self.thinking,
            Some(Thinking::Enabled { display, .. } | Thinking::Adaptive { display })
                if display == UPDATES_DISPLAY
        )
    }
}

/// How hard an adaptive-thinking row thinks.
#[derive(Debug, PartialEq, Serialize)]
struct OutputConfig<'a> {
    effort: &'a str,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SystemBlock {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum WireMessage<'a> {
    User {
        content: WireContent,
    },
    Assistant {
        content: Vec<AssistantBlock>,
    },
    /// Anthropic's effort-only system message (per-message effort beta): a level change inside `messages`.
    System {
        content: Vec<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output_config: Option<OutputConfig<'a>>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireContent {
    Text(String),
    Blocks(Vec<UserBlock>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UserBlock {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: ImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: String,
        content: WireContent,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

impl UserBlock {
    /// The slot a marker goes in: text, tool results and images take one.
    fn cache_slot(&mut self) -> Option<&mut Option<CacheControl>> {
        match self {
            UserBlock::Text { cache_control, .. }
            | UserBlock::ToolResult { cache_control, .. }
            | UserBlock::Image { cache_control, .. } => Some(cache_control),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AssistantBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        signature: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: JsonObject,
    },
    /// A paused reply's block, sent as the provider sent it.
    #[serde(untagged)]
    Raw(Value),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ImageSource {
    Base64 { media_type: String, data: String },
}

#[derive(Serialize)]
#[serde(untagged)]
enum WireTool {
    Function(FunctionTool),
    Server(ServerTool),
}

impl WireTool {
    /// The slot the cache marker goes in, whichever variant this is.
    fn cache_slot(&mut self) -> &mut Option<CacheControl> {
        match self {
            WireTool::Function(tool) => &mut tool.cache_control,
            WireTool::Server(tool) => &mut tool.cache_control,
        }
    }
}

#[derive(Serialize)]
struct FunctionTool {
    name: String,
    description: String,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// A tool the provider runs itself, such as `web_search_20250305`: `kind` is the entry as the row
/// names it, `name` is the entry without its `_YYYYMMDD` suffix.
#[derive(Serialize)]
struct ServerTool {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

/// The name a server tool goes by: the entry without a trailing `_YYYYMMDD` version suffix, so
/// `web_search_20250305` becomes `web_search`. An entry with no such suffix is returned unchanged.
fn server_tool_name(kind: &str) -> &str {
    let Some(split) = kind.len().checked_sub(9) else {
        return kind;
    };
    match kind.split_at_checked(split) {
        Some((head, suffix))
            if suffix.starts_with('_') && suffix.as_bytes()[1..].iter().all(u8::is_ascii_digit) =>
        {
            head
        }
        _ => kind,
    }
}

/// The transcript passes through the shared transform before it is built. The marker, when set,
/// goes on last, once the body is whole, so the budget counts what is actually sent.
pub(super) fn build<'a>(
    model: &'a Model,
    context: &Context,
    marker: Option<CacheControl>,
    message_window: usize,
    level: ThinkingLevel,
    budgets: ThinkingBudgets,
) -> Result<Request<'a>> {
    let Some(max_tokens) = output_cap::for_request(model, context) else {
        bail!(
            "model {}/{} has no maxTokens; set maxTokens in models.toml",
            model.provider,
            model.id
        );
    };
    let transcript = transform_messages(context, model);
    let thinking = thinking_request(model, max_tokens, level, budgets);
    let per_message = model.per_message_effort_beta().is_some()
        && matches!(thinking, Some(Thinking::Adaptive { .. }));
    let trail = if per_message {
        effort_trail(&transcript)
    } else {
        EffortTrail::default()
    };
    let output_config = matches!(thinking, Some(Thinking::Adaptive { .. })).then(|| OutputConfig {
        effort: wire_effort(model, trail.top.unwrap_or(level)),
    });
    let breakpoints = model
        .max_cache_breakpoints
        .map_or(DEFAULT_MAX_BREAKPOINTS, |n| n as usize);
    // On a row with an identity block the folder's own text goes in a second block, so the shared
    // text before it has a marker of its own. A row without one, a request with no marker, or a row
    // with fewer slots than the provider's limit, keeps one block.
    let mut shared = system_text(context, &transcript);
    let tail = shared
        .as_mut()
        .filter(|_| {
            marker.is_some()
                && model.system_identity.is_some()
                && breakpoints >= DEFAULT_MAX_BREAKPOINTS
        })
        .and_then(|text| folder_tail_start(text).map(|at| text.split_off(at)));
    let mut system = system_blocks(model, shared.into_iter().chain(tail));
    // A hosted tool exists for the web_search sub-request, which declares no function tool, so a
    // request with function tools carries none: each one costs prompt tokens on every request.
    let hosted: &[String] = match context.tools.as_deref() {
        Some([_, ..]) => &[],
        _ => &model.hosted_tools,
    };
    let mut tools: Vec<WireTool> = hosted
        .iter()
        .map(|kind| {
            WireTool::Server(ServerTool {
                kind: kind.clone(),
                name: server_tool_name(kind).to_owned(),
                cache_control: None,
            })
        })
        .chain(
            context
                .tools
                .iter()
                .flatten()
                .map(|tool| WireTool::Function(wire_tool(tool, &model.wire_tool_names))),
        )
        .collect();
    let mut messages = wire_messages(&transcript, model, &trail.changes);
    // When the current effort differs from the one in force at the end of the history, the current
    // effort goes last as an effort-only system message. With no recorded level the top-level
    // effort already declares it, so no marker goes out.
    let in_force = trail.last.or(trail.top);
    if per_message
        && in_force.is_some_and(|prev| wire_effort(model, prev) != wire_effort(model, level))
    {
        messages.push(effort_message(model, level));
    }
    if let Some(marker) = marker {
        place_markers(
            marker,
            message_window,
            breakpoints,
            &mut system,
            &mut tools,
            &mut messages,
        );
    }
    Ok(Request {
        model: &model.id,
        max_tokens,
        thinking,
        output_config,
        stream: true,
        system,
        messages,
        tools,
    })
}

/// The levels a per-message row's transcript records. `top` is the first recorded level, which the
/// top-level `output_config` keeps, so the cached prefix never moves. `changes` maps the transcript's
/// assistant ordinal to a later recorded level that differs from the one before it: an effort-only
/// system message goes before that reply. `last` is the last recorded level.
#[derive(Default)]
struct EffortTrail {
    top: Option<ThinkingLevel>,
    changes: BTreeMap<usize, ThinkingLevel>,
    last: Option<ThinkingLevel>,
}

fn effort_trail(transcript: &[Message]) -> EffortTrail {
    let mut trail = EffortTrail::default();
    let replies = transcript.iter().filter_map(|message| match message {
        Message::Assistant(reply) => Some(reply),
        Message::User(_) | Message::Custom(_) | Message::System(_) | Message::ToolResult(_) => None,
    });
    for (ordinal, reply) in replies.enumerate() {
        let Some(level) = reply
            .thinking_level
            .as_deref()
            .and_then(ThinkingLevel::from_name)
        else {
            continue;
        };
        match trail.last {
            None => trail.top = Some(level),
            Some(last) if last != level => {
                trail.changes.insert(ordinal, level);
            }
            Some(_) => {}
        }
        trail.last = Some(level);
    }
    trail
}

fn effort_message<'a>(model: &'a Model, level: ThinkingLevel) -> WireMessage<'a> {
    WireMessage::System {
        content: Vec::new(),
        output_config: Some(OutputConfig {
            effort: wire_effort(model, level),
        }),
    }
}

/// Spends the budget in order: the last two system blocks, the last tool, then the newest user
/// messages up to the window. A message with no markable block takes no slot.
///
/// Unsplit, those blocks are the identity block, when the row has one, and the system text. Split,
/// they are the shared text, which a session in another folder reads, and the tail after it, so the
/// identity block goes unmarked: the shared text's prefix holds it.
fn place_markers(
    marker: CacheControl,
    message_window: usize,
    breakpoints: usize,
    system: &mut [SystemBlock],
    tools: &mut [WireTool],
    messages: &mut [WireMessage<'_>],
) {
    let mut left = breakpoints;
    let from = system.len().saturating_sub(2);
    for SystemBlock::Text { cache_control, .. } in system.iter_mut().skip(from) {
        if spend(&mut left) {
            *cache_control = Some(marker);
        }
    }
    if let Some(tool) = tools.last_mut().filter(|_| spend(&mut left)) {
        *tool.cache_slot() = Some(marker);
    }
    let mut window = message_window.min(left);
    for message in messages.iter_mut().rev() {
        if window == 0 {
            break;
        }
        let WireMessage::User { content } = message else {
            continue;
        };
        if stamp_user(content, marker) {
            window -= 1;
        }
    }
}

/// Takes one slot from the budget when one is left.
fn spend(left: &mut usize) -> bool {
    if *left == 0 {
        return false;
    }
    *left -= 1;
    true
}

/// Marks a user message's last text or tool-result block. Bare text is promoted to a block array
/// first, because a marker can only sit on a block. Returns whether a marker was placed.
fn stamp_user(content: &mut WireContent, marker: CacheControl) -> bool {
    if let WireContent::Text(text) = content {
        let text = std::mem::take(text);
        *content = WireContent::Blocks(vec![UserBlock::Text {
            text,
            cache_control: Some(marker),
        }]);
        return true;
    }
    let WireContent::Blocks(blocks) = content else {
        return false;
    };
    match blocks.iter_mut().rev().find_map(UserBlock::cache_slot) {
        Some(slot) => {
            *slot = Some(marker);
            true
        }
        None => false,
    }
}

/// The row's identity block first when it sets one, then Frank's system text in the parts given.
fn system_blocks(model: &Model, text: impl Iterator<Item = String>) -> Vec<SystemBlock> {
    model
        .system_identity
        .iter()
        .cloned()
        .chain(text)
        .map(|text| SystemBlock::Text {
            text,
            cache_control: None,
        })
        .collect()
}

/// The opening of each system-prompt section that differs between chats or lanes: a root chat's
/// root context, handoff note and memory guidance, then a lane's task and the folder.
const TAIL_SECTIONS: [&str; 5] = [
    "<root_context>\n",
    "<handoff_note>\n",
    "# Memory Guidance\n",
    "<task_context>\n",
    "<cwd>\n",
];

/// Where the per-chat text starts: at the first of those openings that follows the
/// `project_context` section, or, in a text without one, a blank line after any closing tag, so a
/// tag quoted inside a section does not count. When none does, at the last `cwd` section. The blank
/// line stays with the text before it, so the two parts join back into the same bytes.
fn folder_tail_start(text: &str) -> Option<usize> {
    const PROJECT_END: &str = "\n</project_context>\n\n";
    let has_project = text.contains(PROJECT_END);
    text.match_indices("\n\n")
        .map(|(blank, gap)| (blank, blank + gap.len()))
        .find(|&(blank, at)| {
            TAIL_SECTIONS.iter().any(|open| text[at..].starts_with(open))
                && if has_project {
                    text[..at].ends_with(PROJECT_END)
                } else {
                    text[..blank]
                        .rsplit('\n')
                        .next()
                        .is_some_and(|line| line.starts_with("</") && line.ends_with('>'))
                }
        })
        .map(|(_, at)| at)
        .or_else(|| text.rfind("\n\n<cwd>\n").map(|blank| blank + "\n\n".len()))
}

/// The system prompt, then every system message, as one text. Empty parts are skipped.
fn system_text(context: &Context, transcript: &[Message]) -> Option<String> {
    let parts: Vec<&str> = context
        .system_prompt
        .iter()
        .map(String::as_str)
        .chain(transcript.iter().filter_map(|message| match message {
            Message::System(system) => Some(system.content.as_str()),
            Message::User(_)
            | Message::Custom(_)
            | Message::Assistant(_)
            | Message::ToolResult(_) => None,
        }))
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Consecutive tool results form one user message. Anthropic requires each result to answer the
/// tool_use in the message just before, so a run is never split. `changes` names the assistant
/// replies that get an effort-only system message before them.
///
/// A paused reply replays its raw blocks only while nothing but replies follows it. In completed
/// history it is built like any other reply, because a `server_tool_use` replayed without its
/// result is refused.
fn wire_messages<'a>(
    transcript: &[Message],
    model: &'a Model,
    changes: &BTreeMap<usize, ThinkingLevel>,
) -> Vec<WireMessage<'a>> {
    let id_max = tool_use_id_max(model);
    let mut wire = Vec::new();
    let trailing = transcript
        .iter()
        .rposition(|message| {
            matches!(
                message,
                Message::User(_) | Message::Custom(_) | Message::ToolResult(_)
            )
        })
        .map_or(0, |last| last + 1);
    let mut index = 0;
    let mut ordinal = 0;
    while index < transcript.len() {
        match &transcript[index] {
            Message::System(_) => index += 1,
            Message::User(user) => {
                if let Some(content) = user_content(&user.content) {
                    wire.push(WireMessage::User { content });
                }
                index += 1;
            }
            Message::Custom(custom) => {
                if let Some(content) = user_content(&custom.content) {
                    wire.push(WireMessage::User { content });
                }
                index += 1;
            }
            Message::Assistant(assistant) => {
                if let Some(&level) = changes.get(&ordinal) {
                    wire.push(effort_message(model, level));
                }
                ordinal += 1;
                let replay = index >= trailing
                    && !assistant.paused_blocks.is_empty()
                    && assistant.api == model.api
                    && assistant.provider == model.provider
                    && assistant.model == model.id;
                let content = if replay {
                    assistant
                        .paused_blocks
                        .iter()
                        .cloned()
                        .map(AssistantBlock::Raw)
                        .collect()
                } else {
                    assistant_blocks(assistant, model)
                };
                if !content.is_empty() {
                    wire.push(WireMessage::Assistant { content });
                }
                index += 1;
            }
            Message::ToolResult(_) => {
                let mut blocks = Vec::new();
                while let Some(Message::ToolResult(result)) = transcript.get(index) {
                    blocks.push(tool_result(result, id_max));
                    index += 1;
                }
                wire.push(WireMessage::User {
                    content: WireContent::Blocks(blocks),
                });
            }
        }
    }
    wire
}

fn user_content(content: &UserMessageContent) -> Option<WireContent> {
    match content {
        UserMessageContent::Text(text) => {
            (!text.trim().is_empty()).then(|| WireContent::Text(text.clone()))
        }
        UserMessageContent::Blocks(blocks) => {
            let parts: Vec<UserBlock> = blocks
                .iter()
                .filter_map(|block| match block {
                    UserContent::Text(text) => {
                        (!text.text.trim().is_empty()).then(|| UserBlock::Text {
                            text: text.text.clone(),
                            cache_control: None,
                        })
                    }
                    UserContent::Image(image_content) => Some(image(image_content)),
                })
                .collect();
            (!parts.is_empty()).then_some(WireContent::Blocks(parts))
        }
    }
}

fn assistant_blocks(message: &AssistantMessage, model: &Model) -> Vec<AssistantBlock> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) => {
                (!text.text.trim().is_empty()).then(|| AssistantBlock::Text {
                    text: text.text.clone(),
                })
            }
            AssistantContent::Thinking(thinking) => thinking_block(thinking),
            AssistantContent::ToolCall(call) => Some(AssistantBlock::ToolUse {
                id: tool_use_id(&call.id, tool_use_id_max(model)),
                name: tool_names::to_wire(&model.wire_tool_names, &call.name),
                input: call.arguments.clone(),
            }),
        })
        .collect()
}

/// A signed block replays with its signature, which the API checks. A redacted block replays
/// only with its opaque data. Unsigned thinking replays as plain text, and empty unsigned
/// thinking is dropped.
fn thinking_block(thinking: &ThinkingContent) -> Option<AssistantBlock> {
    let signature = thinking
        .thinking_signature
        .as_deref()
        .filter(|signature| !signature.trim().is_empty());
    if thinking.redacted == Some(true) {
        return signature.map(|data| AssistantBlock::RedactedThinking {
            data: data.to_owned(),
        });
    }
    match signature {
        Some(signature) => Some(AssistantBlock::Thinking {
            thinking: thinking.thinking.clone(),
            signature: signature.to_owned(),
        }),
        None => (!thinking.thinking.trim().is_empty()).then(|| AssistantBlock::Text {
            text: thinking.thinking.clone(),
        }),
    }
}

fn tool_result(result: &ToolResultMessage, id_max: usize) -> UserBlock {
    UserBlock::ToolResult {
        tool_use_id: tool_use_id(&result.tool_call_id, id_max),
        content: media_content(&result.content),
        is_error: result.is_error,
        cache_control: None,
    }
}

/// Text alone joins with newlines. With an image, the blocks stay in order, and a placeholder
/// leads when there is no text, because the API rejects a result that holds only an image.
fn media_content(content: &[UserContent]) -> WireContent {
    let has_image = content
        .iter()
        .any(|block| matches!(block, UserContent::Image(_)));
    if !has_image {
        let text = content
            .iter()
            .filter_map(|block| match block {
                UserContent::Text(text) => Some(text.text.as_str()),
                UserContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return WireContent::Text(text);
    }
    let mut blocks: Vec<UserBlock> = content
        .iter()
        .filter_map(|block| match block {
            UserContent::Text(text) => (!text.text.trim().is_empty()).then(|| UserBlock::Text {
                text: text.text.clone(),
                cache_control: None,
            }),
            UserContent::Image(image_content) => Some(image(image_content)),
        })
        .collect();
    let has_text = blocks
        .iter()
        .any(|block| matches!(block, UserBlock::Text { .. }));
    if !has_text {
        blocks.insert(
            0,
            UserBlock::Text {
                text: IMAGE_ONLY_PLACEHOLDER.to_owned(),
                cache_control: None,
            },
        );
    }
    WireContent::Blocks(blocks)
}

fn image(image_content: &ImageContent) -> UserBlock {
    UserBlock::Image {
        source: ImageSource::Base64 {
            media_type: image_content.mime_type.clone(),
            data: image_content.data.clone(),
        },
        cache_control: None,
    }
}

fn wire_tool(tool: &Tool, wire_names: &[String]) -> FunctionTool {
    let (input_schema, union_note) = input_schema(&tool.parameters);
    let description = match union_note {
        Some(note) => format!("{}\n\n{note}", tool.description),
        None => tool.description.clone(),
    };
    FunctionTool {
        name: tool_names::to_wire(wire_names, &tool.name),
        description,
        cache_control: None,
        input_schema,
    }
}

/// The tool's whole `parameters` object, so keys such as `additionalProperties` reach the model.
/// `type` is always `object`; `properties` and `required` are filled in only when missing or null.
/// A top-level union is translated by `translate_top_level_union`; its sentence is returned too.
fn input_schema(parameters: &Value) -> (Value, Option<String>) {
    let mut schema = parameters.as_object().cloned().unwrap_or_default();
    schema.insert("type".to_owned(), json!("object"));
    for (key, default) in [("properties", json!({})), ("required", json!([]))] {
        if schema.get(key).is_none_or(Value::is_null) {
            schema.insert(key.to_owned(), default);
        }
    }
    let union_note = translate_top_level_union(&mut schema);
    (Value::Object(schema), union_note)
}

/// Anthropic rejects a tool's `input_schema` whose top level carries `oneOf`, `allOf` or `anyOf`
/// (HTTP 400: "input_schema does not support oneOf, allOf, or anyOf at the top level"). This
/// removes those keywords and carries the requirement in keywords it accepts. An `allOf` branch of
/// the form `{"required": [...]}` is conjunctive, so its keys join the schema's `required`. The
/// `anyOf` and `oneOf` branches of that form are disjunctive: `minProperties` becomes the smallest
/// branch's key count, so a call carrying none of the keys still fails, and the sentence returned
/// names the groups for the model. A branch of any other shape names nothing and is dropped.
/// `crates/frank-agent`'s validator compiles the untranslated `parameters`, so the union keeps its
/// exact refusal before the tool runs.
fn translate_top_level_union(schema: &mut Map<String, Value>) -> Option<String> {
    let mut found = false;
    let mut conjunctive: Vec<String> = Vec::new();
    let mut groups: Vec<Vec<String>> = Vec::new();
    for keyword in ["anyOf", "oneOf", "allOf"] {
        let Some(branches) = schema.remove(keyword) else {
            continue;
        };
        found = true;
        for branch in branches.as_array().into_iter().flatten() {
            let Some(keys) = branch.get("required").and_then(Value::as_array) else {
                continue;
            };
            let keys = keys.iter().filter_map(|key| key.as_str().map(str::to_owned));
            if keyword == "allOf" {
                conjunctive.extend(keys);
            } else {
                groups.push(keys.collect());
            }
        }
    }
    if !found {
        return None;
    }
    if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) {
        for key in conjunctive {
            if !required.iter().any(|existing| existing.as_str() == Some(&key)) {
                required.push(json!(key));
            }
        }
    }
    let smallest = groups.iter().map(Vec::len).min()?;
    schema
        .entry("minProperties")
        .or_insert(json!(smallest));
    let named: Vec<String> = groups
        .iter()
        .map(|keys| {
            keys.iter()
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .collect();
    Some(format!(
        "A call must carry at least one of: {}",
        named.join(" or ")
    ))
}

/// Anthropic accepts only `[A-Za-z0-9_-]` in an id, at most 64 characters. Other characters map
/// to `_`, so a tool_use and its tool_result still agree.
fn tool_use_id_max(model: &Model) -> usize {
    model
        .tool_use_id_max
        .map_or(DEFAULT_TOOL_USE_ID_MAX, |n| n as usize)
}

fn tool_use_id(id: &str, max: usize) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(max)
        .collect()
}

/// The thinking block for a request capped at `max_tokens`. A row without reasoning gets none. The
/// budget stays under the cap: `min(budget, max(0, max_tokens - 1024))`. The cap is the row's own,
/// or a lower one when the prompt nears the window (`output_cap`); a lowered cap with no room for a
/// budget the API accepts sends `disabled`. A changed budget restarts the cached messages, so a
/// lowered cap costs cache only once it is within 1024 of the budget; an adaptive row has no budget.
/// The budget is the level's value in `budgets`, which comes from the `thinkingBudgets` settings.
fn thinking_request(
    model: &Model,
    max_tokens: u32,
    level: ThinkingLevel,
    budgets: ThinkingBudgets,
) -> Option<Thinking> {
    if !model.reasoning {
        return None;
    }
    let display = if budgets.progress_updates && model.progress_updates == Some(true) {
        UPDATES_DISPLAY
    } else {
        THINKING_DISPLAY
    };
    if model.adaptive_thinking == Some(true) {
        return Some(Thinking::Adaptive { display });
    }
    let Some(budget) = thinking_budget(level, budgets) else {
        return Some(Thinking::Disabled);
    };
    let min_output = model.min_output_tokens.unwrap_or(DEFAULT_MIN_OUTPUT_TOKENS);
    let room = max_tokens.saturating_sub(min_output);
    let budget_tokens = match budget.min(room) {
        // A zero budget takes the minimum output.
        0 => min_output,
        fitted => fitted,
    };
    let lowered = model.max_tokens.is_some_and(|own| max_tokens < own);
    let cut_too_small = budget_tokens < budget && budget_tokens < MIN_THINKING_BUDGET;
    if lowered && (budget_tokens >= max_tokens || cut_too_small) {
        return Some(Thinking::Disabled);
    }
    Some(Thinking::Enabled {
        budget_tokens,
        display,
    })
}

/// The `output_config.effort` a level sends on an adaptive row: the row's `thinkingLevelMap` entry,
/// else the protocol default.
fn wire_effort(model: &Model, level: ThinkingLevel) -> &str {
    model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.get(level.name()))
        .map_or_else(|| adaptive_effort(level), String::as_str)
}

/// The `output_config.effort` a level sends on an adaptive row. Adaptive rows refuse `disabled`
/// (the API's own error says to use adaptive with an effort), so `off` and `minimal` send `low`.
fn adaptive_effort(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off | ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

/// The budget a level sends, from the `thinkingBudgets` settings. `xhigh` and `max` take the
/// `high` value. `off` has no budget and sends `disabled`.
fn thinking_budget(level: ThinkingLevel, budgets: ThinkingBudgets) -> Option<u32> {
    match level {
        ThinkingLevel::Off => None,
        ThinkingLevel::Minimal => Some(budgets.minimal),
        ThinkingLevel::Low => Some(budgets.low),
        ThinkingLevel::Medium => Some(budgets.medium),
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => Some(budgets.high),
    }
}
