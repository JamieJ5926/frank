//! The `ask` tool: the model asks the user choice questions mid-turn. Each call hands the
//! questions to the chat screen over `AskSender` and returns at once. A task it spawns waits for
//! the answers on the reply channel and pushes them into the chat's `AnswerInbox`, which delivers
//! them as a user message. Print mode builds no sender, so the tool is never offered there.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{
    Answer, JsonObject, Message, Question, TextContent, Tool, UserContent, UserMessageContent,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::answers::AnswerInbox;
use crate::host::{AskSender, LaneHost};
use frank_config::text::{AskText, fill};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::prefix::URL_PREFIX;
use frank_tools::device::resolve;
use frank_tools::write;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("ask");
/// The `details.status` of an ask whose answers have not arrived yet. The UI keeps its card pending.
pub const OPEN_STATUS: &str = "open";

/// The prefix of the user message an answer arrives as: `ANSWER_PREFIX` + question id + `: ` + text.
pub const ANSWER_PREFIX: &str = "Answer to question ";

/// The most questions one `ask` call may put.
pub const MAX_QUESTIONS: usize = 2;

/// The file kinds a question's `read` may name: Markdown, HTML and PDF pages, and the pictures the web page shows.
const READABLE: [&str; 11] = [
    "md", "markdown", "html", "htm", "pdf", "png", "jpg", "jpeg", "gif", "webp", "svg",
];

/// The question id an answer message answers: the text between `ANSWER_PREFIX` and the first `: `.
pub fn answered_question(text: &str) -> Option<&str> {
    let rest = text.strip_prefix(ANSWER_PREFIX)?;
    let (id, _) = rest.split_once(": ")?;
    Some(id)
}

pub fn entry<C, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card {
            args: Some(card_args),
            ..Card::NONE
        },
    }
}

fn build<C, H: LaneHost>(env: &ToolEnv<'_, C, H>) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(sender) = env.host.services.ask() else {
        return Ok(None);
    };
    Ok(Some(ToolDefinition {
        tool: Box::new(AskTool::new(
            sender.clone(),
            env.text.tools.ask.clone(),
            env.text.common.aborted.clone(),
            Arc::clone(env.host.services.answers()),
            env.cwd.to_path_buf(),
        )),
        prompt_snippet: Some(prompt_snippet()),
    }))
}

const DESCRIPTION: &str = include_str!("../../../../assets/prompts/ask_tool.md");
const PARAMS: &str = include_str!("../../../../assets/prompts/ask_params.md");

/// A function because `trim_end` is not `const`, so the asset's trailing newline is dropped here.
pub fn prompt_snippet() -> &'static str {
    include_str!("../../../../assets/prompts/ask_snippet.md").trim_end()
}

#[derive(Debug)]
pub struct AskRequest {
    /// The tool call id, which names the question for the rest of its life.
    pub id: String,
    pub questions: Vec<Question>,
    pub reply: oneshot::Sender<Vec<Answer>>,
    /// The row the picker appends after the options.
    pub other_label: String,
    /// The preset a preview card loops over the picker, `None` for a plain question.
    pub preview: Option<String>,
}

#[derive(Deserialize)]
struct Params {
    questions: Vec<Question>,
}

pub struct AskTool {
    definition: Tool,
    sender: AskSender,
    text: AskText,
    aborted: String,
    answers: Arc<AnswerInbox>,
    /// The chat's folder: a question's relative picture path is made absolute from it.
    cwd: PathBuf,
}

/// An ask the model raised whose answers have not reached it: the id and questions a re-raised
/// picker needs, and the other-row label the picker shows.
#[derive(Debug)]
pub struct OpenQuestion {
    pub id: String,
    pub questions: Vec<Question>,
    pub other_label: String,
}

impl AskTool {
    pub fn new(
        sender: AskSender,
        text: AskText,
        aborted: String,
        answers: Arc<AnswerInbox>,
        cwd: PathBuf,
    ) -> Self {
        let description = fill(
            DESCRIPTION.trim_end(),
            &[("otherLabel", text.other_label.as_str())],
        );
        Self {
            definition: Tool {
                name: NAME.as_str().to_owned(),
                description,
                parameters: parameters(),
            },
            sender,
            text,
            aborted,
            answers,
            cwd,
        }
    }

    async fn run(&self, call_id: &str, args: &JsonObject) -> Result<AgentToolResult> {
        let Params { mut questions } = Params::deserialize(args).map_err(|error| {
            anyhow!(fill(
                &self.text.invalid_args,
                &[("error", error.to_string().as_str())]
            ))
        })?;
        if let Some(error) = self.validate(&questions) {
            return Ok(AgentToolResult::error(error));
        }
        if let Some(error) = self.resolve_pictures(&mut questions) {
            return Ok(AgentToolResult::error(error));
        }
        if let Some(error) = self.resolve_reads(&mut questions) {
            return Ok(AgentToolResult::error(error));
        }

        let (reply, answered) = oneshot::channel();
        if self
            .sender
            .send(AskRequest {
                id: call_id.to_owned(),
                questions: questions.clone(),
                reply,
                other_label: self.text.other_label.clone(),
                preview: None,
            })
            .is_err()
        {
            bail!(self.aborted.clone());
        }
        let details = json!({ "status": OPEN_STATUS, "id": call_id, "questions": questions });
        // A dropped reply (the turn ended or the client went away) records nothing: no answer was
        // given, so the question stays open in the transcript and is re-raised at the next attach.
        let id = call_id.to_owned();
        let text = self.text.clone();
        let inbox = Arc::clone(&self.answers);
        tokio::task::spawn_local(async move {
            if let Ok(answers) = answered.await {
                inbox.push_answer(&id, &answer_message(&text, &id, &questions, &answers));
            }
        });
        Ok(text_result(
            fill(&self.text.open, &[("id", call_id)]),
            Some(details),
        ))
    }

    /// Makes each question's picture path absolute from the chat's folder. Only an empty path is refused;
    /// a missing or unreadable picture stays on the question for the web page to name.
    fn resolve_pictures(&self, questions: &mut [Question]) -> Option<String> {
        for question in questions {
            let id = question.id.clone();
            let Some(picture) = &mut question.picture else {
                continue;
            };
            let given = picture.path.trim();
            if given.is_empty() {
                return Some(format!("Error: question {id}: picture has no path"));
            }
            let path = Path::new(given);
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                self.cwd.join(path)
            };
            picture.path = absolute.to_string_lossy().into_owned();
        }
        None
    }

    /// Makes each question's read path absolute from the chat's folder and checks the file is one the page can
    /// read there. The first problem, as the error text the model sees.
    fn resolve_reads(&self, questions: &mut [Question]) -> Option<String> {
        for question in questions {
            let id = question.id.clone();
            let Some(read) = &mut question.read else {
                continue;
            };
            let given = read.path.trim();
            if given.is_empty() {
                return Some(format!("Error: question {id}: read has no path"));
            }
            let path = Path::new(given);
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                self.cwd.join(path)
            };
            let why = if !absolute.exists() {
                Some("does not exist")
            } else if !absolute.is_file() {
                Some("is not a file")
            } else if !has_readable_ext(&absolute) {
                Some(
                    "is not a file to read (use Markdown, HTML or PDF: md, html, pdf, or a picture: png, jpg, jpeg, gif, webp, svg)",
                )
            } else if absolute.to_str().is_none() {
                Some("path is not UTF-8")
            } else {
                None
            };
            if let Some(why) = why {
                return Some(format!(
                    "Error: question {id}: read {} {why}",
                    absolute.display()
                ));
            }
            read.path = absolute.to_string_lossy().into_owned();
        }
        None
    }

    /// The first rule a question list breaks, as the error text the model sees. Reserved labels are
    /// checked across every question before any id or label, as the reference implementation does.
    fn validate(&self, questions: &[Question]) -> Option<String> {
        if questions.len() > MAX_QUESTIONS {
            return Some(fill(
                &self.text.too_many_questions,
                &[
                    ("max", MAX_QUESTIONS.to_string().as_str()),
                    ("count", questions.len().to_string().as_str()),
                ],
            ));
        }
        let reserved = questions
            .iter()
            .flat_map(|question| &question.options)
            .find(|option| {
                option.label == self.text.other_label
                    || self.text.reserved_labels.contains(&option.label)
            });
        if let Some(option) = reserved {
            return Some(fill(
                &self.text.reserved_label,
                &[("label", option.label.as_str())],
            ));
        }
        let mut ids = HashSet::new();
        for question in questions {
            if !ids.insert(question.id.as_str()) {
                return Some(fill(
                    &self.text.duplicate_id,
                    &[("id", question.id.as_str())],
                ));
            }
            let mut labels = HashSet::new();
            for option in &question.options {
                if !labels.insert(option.label.as_str()) {
                    return Some(fill(
                        &self.text.duplicate_label,
                        &[("label", option.label.as_str())],
                    ));
                }
            }
        }
        None
    }
}

/// Whether `path`'s extension is one of the file kinds a question's `read` may name.
fn has_readable_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| READABLE.iter().any(|known| known.eq_ignore_ascii_case(extension)))
}

/// The message an answer arrives as: `ANSWER_PREFIX`, the question id, then the answer text. A
/// count that does not match the questions is the error text the model sees instead.
pub fn answer_message(
    text: &AskText,
    id: &str,
    questions: &[Question],
    answers: &[Answer],
) -> String {
    let body = if questions.len() == answers.len() {
        answer_body(text, questions, answers)
    } else {
        text.answer_count.clone()
    };
    format!("{ANSWER_PREFIX}{id}: {body}")
}

/// The asks in `messages` whose answers have not come back: an ask result with status open and no
/// later user message that answers its id. In the order the model raised them.
pub fn open_questions_in(messages: &[Message], text: &AskText) -> Vec<OpenQuestion> {
    messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let Message::ToolResult(result) = message else {
                return None;
            };
            let questions = open_ask_details(result.details.as_ref(), &result.tool_call_id)?;
            let id = result.tool_call_id.as_str();
            (!answered(&messages[index + 1..], id)).then(|| OpenQuestion {
                id: id.to_owned(),
                questions,
                other_label: text.other_label.clone(),
            })
        })
        .collect()
}

/// Brings `open`, the `open_questions_in` of a branch, up to date with the messages `appended` to
/// it since.
pub fn extend_open_questions(open: &mut Vec<OpenQuestion>, appended: &[Message], text: &AskText) {
    open.retain(|question| !answered(appended, &question.id));
    open.extend(open_questions_in(appended, text));
}

/// Whether a user message of `later` answers the ask `id`.
fn answered(later: &[Message], id: &str) -> bool {
    let prefix = format!("{ANSWER_PREFIX}{id}: ");
    later.iter().any(|message| {
        matches!(
            message,
            Message::User(user)
                if matches!(&user.content, UserMessageContent::Text(body) if body.starts_with(&prefix))
        )
    })
}

/// The questions of an ask result whose answers are pending: its details read as an open ask with
/// the given call id. Read from the details, not the tool name, because a model reaches `ask` as
/// `write fr://ask`.
pub fn open_ask_details(details: Option<&Value>, call_id: &str) -> Option<Vec<Question>> {
    #[derive(Deserialize)]
    struct OpenDetails {
        status: String,
        id: String,
        questions: Vec<Question>,
    }
    let open = OpenDetails::deserialize(details?).ok()?;
    (open.status == OPEN_STATUS && open.id == call_id).then_some(open.questions)
}

/// Whether a tool call is the `ask` tool: a direct `ask` call, or a `write` to the `ask` device.
pub fn is_ask_call(name: &str, args: &JsonObject) -> bool {
    if name == NAME.as_str() {
        return true;
    }
    name == write::NAME.as_str()
        && args
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| resolve(path) == format!("{URL_PREFIX}{}", NAME.as_str()).as_str())
}

/// The answer body: the one question's text, else every question's line under the answers header.
fn answer_body(text: &AskText, questions: &[Question], answers: &[Answer]) -> String {
    if let ([question], [answer]) = (questions, answers) {
        return single_text(text, question, answer);
    }
    let lines: Vec<String> = questions
        .iter()
        .zip(answers)
        .map(|(question, answer)| line_text(text, question, answer))
        .collect();
    fill(
        &text.answers_header,
        &[("lines", lines.join("\n").as_str())],
    )
}

fn single_text(text: &AskText, question: &Question, answer: &Answer) -> String {
    let mut parts = Vec::new();
    if let Some(picked) = picked_text(question, answer) {
        parts.push(fill(&text.selected, &[("picked", picked.as_str())]));
    }
    if let Some(custom) = &answer.custom {
        parts.push(custom_text(text, custom));
    }
    if !parts.is_empty() {
        parts.join("\n")
    } else if question.multi {
        text.no_selection.clone()
    } else {
        text.cancelled.clone()
    }
}

fn custom_text(text: &AskText, custom: &str) -> String {
    if custom.contains('\n') {
        let indented: Vec<String> = custom.split('\n').map(|line| format!("  {line}")).collect();
        fill(
            &text.custom_input,
            &[("text", indented.join("\n").as_str())],
        )
    } else {
        fill(&text.custom_input_inline, &[("text", custom)])
    }
}

fn line_text(text: &AskText, question: &Question, answer: &Answer) -> String {
    let id = question.id.as_str();
    let picked = picked_text(question, answer).map(|labels| {
        if question.multi {
            format!("[{labels}]")
        } else {
            labels
        }
    });
    let custom = answer
        .custom
        .as_ref()
        .map(|custom| format!("{} {}", text.typed_mark, custom.replace('\n', "\n  ")));
    match (picked, custom) {
        (None, None) if question.multi => fill(&text.empty_answer, &[("id", id)]),
        (None, None) => fill(&text.cancelled_answer, &[("id", id)]),
        (None, Some(custom)) => format!("{id}: {custom}"),
        (Some(picked), None) => format!("{id}: {picked}"),
        (Some(picked), Some(custom)) => format!("{id}: {picked} + {custom}"),
    }
}

impl AgentTool for AskTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.run(call_id, args))
    }
}

/// The card header's args: the first question's text as one line, and how many more the call
/// asks. The header is drawn through ratatui, which drops control characters, so each run of line
/// breaks becomes one space.
pub fn card_args(args: &JsonObject) -> Option<String> {
    let questions = args.get("questions")?.as_array()?;
    let question = questions.first()?.get("question")?.as_str()?;
    let parts: Vec<&str> = question
        .split(['\r', '\n'])
        .filter(|part| !part.is_empty())
        .collect();
    let first = parts.join(" ").trim().to_owned();
    Some(match questions.len() {
        0 | 1 => first,
        more => format!("{first} (+{} more)", more - 1),
    })
}

/// The labels an answer picked, as one sentence fragment: every label of a multi question, the one
/// label otherwise.
fn picked_text(question: &Question, answer: &Answer) -> Option<String> {
    if question.multi {
        (!answer.selected.is_empty()).then(|| answer.selected.join(", "))
    } else {
        answer.selected.first().cloned()
    }
}

fn text_result(text: String, details: Option<Value>) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details,
        is_error: false,
        terminate: false,
    }
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "questions": {
                "type": "array",
                "minItems": 1,
                "description": param("questions"),
                "items": {
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "string",
                            "description": param("id")
                        },
                        "question": {
                            "type": "string",
                            "description": param("question")
                        },
                        "options": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "label": {
                                        "type": "string",
                                        "description": param("label")
                                    },
                                    "description": {
                                        "type": "string",
                                        "description": param("description")
                                    }
                                },
                                "required": ["label"],
                                "additionalProperties": false
                            }
                        },
                        "multi": {
                            "type": "boolean",
                            "description": param("multi")
                        },
                        "recommended": {
                            "type": "integer",
                            "minimum": 0,
                            "description": param("recommended")
                        },
                        "detail": {
                            "type": "string",
                            "description": param("detail")
                        },
                        "picture": {
                            "type": "object",
                            "description": param("picture"),
                            "properties": {
                                "path": {
                                    "type": "string",
                                    "description": param("picturePath")
                                },
                                "caption": {
                                    "type": "string",
                                    "description": param("pictureCaption")
                                }
                            },
                            "required": ["path"],
                            "additionalProperties": false
                        },
                        "read": {
                            "type": "object",
                            "description": param("read"),
                            "properties": {
                                "path": {
                                    "type": "string",
                                    "description": param("readPath")
                                },
                                "caption": {
                                    "type": "string",
                                    "description": param("readCaption")
                                }
                            },
                            "required": ["path"],
                            "additionalProperties": false
                        }
                    },
                    "required": ["id", "question", "options"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["questions"],
        "additionalProperties": false
    })
}

fn param(key: &str) -> &'static str {
    let mut bodies = PARAMS
        .split("\n## ")
        .map(|section| section.strip_prefix("## ").unwrap_or(section))
        .filter_map(|section| {
            let (heading, body) = section.split_once('\n').unwrap_or((section, ""));
            (heading == key).then(|| body.trim_end())
        });
    let body = bodies
        .next()
        .unwrap_or_else(|| panic!("ask_params.md has no '{key}' section"));
    if bodies.next().is_some() {
        panic!("ask_params.md holds more than one '{key}' section");
    }
    if body.is_empty() {
        panic!("ask_params.md holds an empty '{key}' section");
    }
    body
}

