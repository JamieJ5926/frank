use std::cell::RefCell;
use std::rc::Rc;

use anyhow::{Result, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use frank_session::session::store::SessionManager;
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("context_notes");

use crate::env::{Entry, Env};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry};

pub const ENTRY: Entry = ToolEntry {
    name: NAME,
    build,
    read_only: false,
    card: Card::NONE,
};

fn build(env: &Env<'_>) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(session) = env.host.services.session.as_ref() else {
        return Ok(None);
    };
    Ok(Some(ToolDefinition {
        tool: Box::new(ContextNotesTool::new(
            std::rc::Rc::clone(session),
            env.limits.max_bytes,
        )),
        prompt_snippet: Some("Read or replace the session branch notebook"),
    }))
}

pub struct ContextNotesTool {
    definition: Tool,
    session: Rc<RefCell<SessionManager>>,
    max_bytes: usize,
}

impl ContextNotesTool {
    pub fn new(session: Rc<RefCell<SessionManager>>, max_bytes: usize) -> Self {
        Self {
            definition: Tool {
                name: "context_notes".into(),
                description: "Read or replace the persistent notebook on the current session branch. Omit text to read, or provide an empty string to clear.".into(),
                parameters: json!({"type":"object","properties":{"text":{"type":"string","description":"Replacement notebook content; an empty string clears it. Omit to read."}},"additionalProperties":false}),
            },
            session,
            max_bytes,
        }
    }
}

impl AgentTool for ContextNotesTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                bail!("Cancelled");
            }
            let (text, details) = if let Some(value) = args.get("text") {
                let text = value
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("text must be a string"))?;
                if text.len() > self.max_bytes {
                    bail!(
                        "Context notes exceed the tool byte limit of {}",
                        self.max_bytes
                    );
                }
                let id = self.session.borrow_mut().append_context_notes(text)?;
                (
                    "Context notes saved.".to_owned(),
                    json!({"entryId": id, "text": text, "bytes": text.len()}),
                )
            } else if let Some((id, text)) = self.session.borrow().context_notes()? {
                let output = if text.is_empty() {
                    "No context notes are stored for this session branch.".to_owned()
                } else {
                    text.clone()
                };
                (output, json!({"entryId": id, "text": text}))
            } else {
                (
                    "No context notes are stored for this session branch.".to_owned(),
                    json!({"text": ""}),
                )
            };
            Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent { text })],
                details: Some(details),
                is_error: false,
                terminate: false,
            })
        })
    }
}
