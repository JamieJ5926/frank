//! `agent://<id>[/<field>]` reads a settled child's result; `history://<id>` reads the child's
//! transcript, newest messages last, capped at `addr.historyMessages`. The id is the registry's
//! own id, looked up exactly, so it may hold spaces. The first `/` starts the field, so a `/`
//! inside an id cannot be addressed. A field is a JSON path into the child's structured `data`,
//! with `/` between keys. A read of a child that has not settled never blocks: it is refused with
//! the child's lane and the `frank lane show` commands that read its live progress. `write` sends
//! `agent://<id>` text to a child through the same session's `Subagents`.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;

use anyhow::{Result, bail};
use frank_lanes::children::{
    ChildId, ChildMessenger, ChildRegistry, ChildResult, ChildStatus, ResultLookup,
};
use frank_tool_trait::types::BoxFuture;
use frank_tools::env::{AddrScheme, ChildMail};
use frank_tools_lanes::tools::task::Subagents;
use frank_types::{AssistantContent, Message, UserContent, UserMessageContent};
use serde_json::Value;

/// The `agent://` and `history://` schemes, and the child mail, one session's `Subagents` answers.
/// `None` where the run has no `Subagents`, so no child scheme or mail is offered.
pub(crate) fn schemes(
    subagents: &Rc<Subagents>,
    history_messages: usize,
) -> Vec<Rc<dyn AddrScheme>> {
    vec![
        Rc::new(AgentScheme {
            subagents: Rc::clone(subagents),
        }),
        Rc::new(HistoryScheme {
            subagents: Rc::clone(subagents),
            history_messages,
        }),
    ]
}

/// The mail `write` sends an `agent://<id>` through, as the tool owned by `subagents`' spawning agent.
pub(crate) fn mail(subagents: &Rc<Subagents>) -> Rc<dyn ChildMail> {
    Rc::new(Mail {
        subagents: Rc::clone(subagents),
        owner: subagents.spawning_agent(),
    })
}

struct AgentScheme {
    subagents: Rc<Subagents>,
}

struct HistoryScheme {
    subagents: Rc<Subagents>,
    history_messages: usize,
}

struct Mail {
    subagents: Rc<Subagents>,
    owner: Option<ChildId>,
}

impl AddrScheme for AgentScheme {
    fn name(&self) -> &'static str {
        "agent"
    }

    fn source(&self, _rest: &str) -> Result<Option<PathBuf>> {
        Ok(None)
    }

    fn read<'a>(&'a self, rest: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let rest = settle(&self.subagents, "agent", rest).await;
            read_agent(&self.subagents.children, &rest)
        })
    }
}

impl AddrScheme for HistoryScheme {
    fn name(&self) -> &'static str {
        "history"
    }

    fn source(&self, _rest: &str) -> Result<Option<PathBuf>> {
        Ok(None)
    }

    fn read<'a>(&'a self, rest: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let rest = settle(&self.subagents, "history", rest).await;
            read_history(&self.subagents.children, self.history_messages, &rest)
        })
    }
}

impl ChildMail for Mail {
    fn message_child<'a>(
        &'a self,
        id: &'a str,
        content: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<String>> + 'a>> {
        self.subagents
            .message_child(self.owner.as_ref(), id, content)
    }

    fn write_mark(&self) -> u64 {
        self.subagents.lane_spawner().map_or(0, |spawner| spawner.write_mark())
    }

    fn persisted(&self, mark: u64, id: &str) -> Pin<Box<dyn Future<Output = Result<(), String>> + '_>> {
        let lanes: Vec<String> = self.subagents.children.row(id).and_then(|row| row.lane).into_iter().collect();
        Box::pin(async move {
            match self.subagents.lane_spawner() {
                Some(spawner) => spawner.persisted(mark, &lanes).await,
                None => Ok(()),
            }
        })
    }
}

/// Resolves the child an address names, as the old `read.rs` did before it read the address, and
/// returns the address with its id replaced by the resolved id (an old lane of a revived child
/// reads as its child). An address with no valid id is returned as it is, for the read to refuse.
async fn settle(subagents: &Subagents, scheme: &str, rest: &str) -> String {
    match split_id(scheme, rest) {
        Ok((id, field)) => {
            let id = subagents.resolve(subagents.spawning_agent().as_ref(), id).await;
            match field {
                Some(field) => format!("{id}/{field}"),
                None => id,
            }
        }
        Err(_) => rest.to_owned(),
    }
}

/// Splits `<id>[/<field>]` at the first `/`. Refuses an empty id.
fn split_id<'a>(scheme: &str, rest: &'a str) -> Result<(&'a str, Option<&'a str>)> {
    let (id, field) = match rest.split_once('/') {
        Some((id, field)) => (id, Some(field.trim_matches('/')).filter(|f| !f.is_empty())),
        None => (rest, None),
    };
    if id.is_empty() {
        bail!("invalid child id in {scheme}://{rest}");
    }
    Ok((id, field))
}

fn read_agent(children: &ChildRegistry, rest: &str) -> Result<String> {
    let (id, field) = split_id("agent", rest)?;
    let result = match children.result(id) {
        ResultLookup::Missing => bail!("{}", no_child(id)),
        ResultLookup::Running => bail!("{}", running_child(children, id)),
        ResultLookup::Settled(result) => *result,
    };
    match field {
        Some(field) => field_of(&result, id, field),
        None => output_of(children, &result, id),
    }
}

/// The refusal for an id this session holds no child under.
fn no_child(id: &str) -> String {
    format!(
        "no child named {id}. `frank lane list` finds the lane the child ran on and \
         `frank lane show <lane> --report` prints its report"
    )
}

/// The refusal for a child that has not settled. `agent://<id>` reads a settled child's result
/// only and never blocks, so the refusal says that, and names the live progress a running child
/// has: its lane's state, its transcript so far, and the report it leaves once it settles.
fn running_child(children: &ChildRegistry, id: &str) -> String {
    let head = format!(
        "child {id} is still running: `agent://{id}` reads a settled child's result only and never \
         blocks, and the result arrives as a message when the child settles"
    );
    match children.row(id).and_then(|row| row.lane) {
        Some(lane) => format!(
            "{head}. Live progress: `frank lane show {lane} --json` (its state) or \
             `frank lane show {lane}` (its transcript so far); `frank lane show {lane} --report` \
             prints the report once it settles"
        ),
        None => format!("{head}; `task` with {{\"wait\":[\"{id}\"]}} returns it once settled"),
    }
}

/// The settled output for `agent://<id>`. A settled-child completion notice points here, so a
/// failed child's text is readable.
fn output_of(children: &ChildRegistry, result: &ChildResult, id: &str) -> Result<String> {
    match result.status {
        ChildStatus::Completed => Ok(result.output.clone()),
        ChildStatus::Running => bail!("{}", running_child(children, id)),
        ChildStatus::Failed | ChildStatus::Cancelled | ChildStatus::Budget => {
            let why = result.error.as_deref().unwrap_or("no error recorded");
            let head = format!("child {id} {}: {why}", status_word(result.status));
            if result.output.is_empty() {
                bail!("{head}");
            } else {
                bail!("{head}\n\n{}", result.output);
            }
        }
    }
}

fn status_word(status: ChildStatus) -> &'static str {
    match status {
        ChildStatus::Running => "running",
        ChildStatus::Completed => "completed",
        ChildStatus::Failed => "failed",
        ChildStatus::Cancelled => "cancelled",
        ChildStatus::Budget => "budget",
    }
}

fn field_of(result: &ChildResult, id: &str, field: &str) -> Result<String> {
    let Some(data) = result.data.as_ref() else {
        bail!("agent://{id}/{field}: child {id} produced no structured data");
    };
    let Some(value) = data.pointer(&format!("/{field}")) else {
        bail!("agent://{id}/{field}: no field {field} in the child's data");
    };
    Ok(match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string_pretty(other)?,
    })
}

fn read_history(children: &ChildRegistry, history_messages: usize, rest: &str) -> Result<String> {
    let (id, field) = split_id("history", rest)?;
    if field.is_some() {
        bail!("history://{id} takes no field: history://<id>");
    }
    let Some(messages) = children.transcript(id) else {
        bail!("{}", no_child(id));
    };
    if messages.is_empty() {
        bail!("child {id} has no transcript");
    }
    let start = messages.len().saturating_sub(history_messages);
    Ok(messages[start..]
        .iter()
        .map(render_message)
        .collect::<Vec<_>>()
        .join("\n\n"))
}

fn render_message(message: &Message) -> String {
    match message {
        Message::System(system) => format!("system: {}", system.content),
        Message::User(user) => match &user.content {
            UserMessageContent::Text(text) => format!("user: {text}"),
            UserMessageContent::Blocks(blocks) => format!("user: {}", render_user(blocks)),
        },
        Message::Custom(custom) => match &custom.content {
            UserMessageContent::Text(text) => format!("user: {text}"),
            UserMessageContent::Blocks(blocks) => format!("user: {}", render_user(blocks)),
        },
        Message::Assistant(assistant) => {
            let parts: Vec<String> = assistant
                .content
                .iter()
                .map(|part| match part {
                    AssistantContent::Text(text) => text.text.clone(),
                    AssistantContent::Thinking(thinking) => {
                        format!("[thinking] {}", thinking.thinking)
                    }
                    AssistantContent::ToolCall(call) => format!("[tool call: {}]", call.name),
                })
                .collect();
            format!("assistant: {}", parts.join("\n"))
        }
        Message::ToolResult(result) => {
            format!(
                "tool {}: {}",
                result.tool_name,
                render_user(&result.content)
            )
        }
    }
}

fn render_user(blocks: &[UserContent]) -> String {
    blocks
        .iter()
        .map(|block| match block {
            UserContent::Text(text) => text.text.clone(),
            UserContent::Image(_) => "[image]".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}
