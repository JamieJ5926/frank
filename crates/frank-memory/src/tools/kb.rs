//! The `kb` tool: searches the knowledge base entries and the project's docs for a query, through
//! the sessions archive's document index. Each row is one entry with its confidence, age, staleness
//! and sources, as `crate::kb::render` prints them.

use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Tool, ToolName};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::kb::{KbLocation, render, search};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::output::text_result;

pub const NAME: ToolName = ToolName::new("kb");

pub fn entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C, H>(env: &ToolEnv<'_, C, H>) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(scope) = env.host.handles.get::<KbScope>() else {
        return Ok(None);
    };
    Ok(Some(ToolDefinition {
        tool: Box::new(KbTool::new((*scope).clone())),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str =
    "Look up the knowledge base entries and project docs before researching";

/// Where `kb` searches: the knowledge base location and the sessions archive that indexes it.
#[derive(Debug, Clone)]
pub struct KbScope {
    pub location: KbLocation,
    pub archive: PathBuf,
    /// The row count a call without `limit` returns, and the most it may ask for: `sessionSearch.maxResults`.
    pub max_results: usize,
}

pub struct KbTool {
    definition: Tool,
    scope: KbScope,
}

impl KbTool {
    pub fn new(scope: KbScope) -> Self {
        Self {
            definition: definition(scope.max_results.max(1)),
            scope,
        }
    }
}

/// The search walks the knowledge base and runs each entry's probe, so it runs on a blocking
/// thread: on the daemon's one runtime thread it would stall every session.
fn search_entries(scope: &KbScope, args: &JsonObject) -> Result<AgentToolResult> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if query.is_empty() {
        bail!("kb requires a non-empty `query`");
    }
    let most = scope.max_results.max(1);
    let limit = args
        .get("limit")
        .and_then(Value::as_f64)
        .map_or(most, |n| n as usize)
        .clamp(1, most);
    let now_ms = i64::try_from(frank_types::now_ms())?;
    let found = search(&query, limit, &scope.location, &scope.archive, now_ms)?;
    Ok(text_result(render(&found)))
}

impl AgentTool for KbTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        let scope = self.scope.clone();
        let args = args.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || search_entries(&scope, &args))
                .await
                .map_err(|error| anyhow!("kb search failed: {error}"))?
        })
    }
}

fn definition(max_results: usize) -> Tool {
    Tool {
        name: NAME.as_str().to_owned(),
        description: format!(
            "Search the knowledge base entries and the project's docs. Each entry gives its id, confidence, age, staleness, claim, sources and file. Returns up to `limit` entries (default {max_results}, at most {max_results})."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Words to find in the entries and docs",
                },
                "limit": {
                    "type": "number",
                    "description": format!("Maximum number of entries to return (default: {max_results}, at most {max_results})"),
                },
            },
            "required": ["query"],
        }),
    }
}
