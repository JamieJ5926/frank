use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow, bail};
use frank_settings::lsp::LspSettings;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::output::text_result;
use frank_tool_api::path_refusal::PathRefusal;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, Tool};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::lsp::{Action, Answer, LspService};
use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("lsp");

pub fn entry<C: AsRef<LspSettings>, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C: AsRef<LspSettings>, H>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    Ok(Some(ToolDefinition {
        tool: Box::new(LspTool::new(
            env.cwd,
            env.config.as_ref(),
            env.text.common.aborted.clone(),
            env.limits.max_bytes,
            env.host
                .handles
                .get::<Arc<dyn PathRefusal + Send + Sync>>()
                .map(|refuser| Arc::clone(&*refuser)),
        )?),
        prompt_snippet: Some(PROMPT_SNIPPET),
    }))
}

pub const PROMPT_SNIPPET: &str =
    "Query a language server for navigation, diagnostics, symbols, or a read-only rename preview";

/// Sets the stop flag when the tool future ends, so a cancelled or dropped call stops the
/// blocking worker that is waiting on the server.
pub struct StopOnDrop(pub Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub struct LspTool {
    cwd: PathBuf,
    service: Arc<LspService>,
    definition: Tool,
    aborted: String,
    max_bytes: usize,
    refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
}

impl LspTool {
    pub fn new(
        cwd: &Path,
        settings: &LspSettings,
        aborted: String,
        max_bytes: usize,
        refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
    ) -> Result<Self> {
        Ok(Self {
            cwd: cwd.to_path_buf(),
            service: Arc::new(LspService::new(cwd, settings)?),
            definition: definition(),
            aborted,
            max_bytes: max_bytes.max(1),
            refuser,
        })
    }

    async fn query(
        &self,
        args: &JsonObject,
        cancel: &CancellationToken,
    ) -> Result<AgentToolResult> {
        let action_name = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("lsp needs an action"))?;
        let action = parse_action(action_name)?;
        let file = args
            .get("file")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("lsp needs a file"))?
            .to_owned();
        let symbol = non_empty_str(args, "symbol");
        let references = matches!(action, Action::References);
        let is_symbols = matches!(
            action,
            Action::Symbols | Action::Diagnostics | Action::WorkspaceSymbols
        );
        // Errors here surface after the refusal, which runs beside the open.
        let position = optional_u32(args, "line")
            .and_then(|line| Ok((line, optional_u32(args, "column")?)))
            .and_then(|(line, column)| {
                if is_symbols {
                    Ok((None, None, None))
                } else {
                    position_target(action_name, symbol, line, column)
                }
            });
        let query = non_empty_str(args, "query");
        let new_name = non_empty_str(args, "new_name");

        let service = Arc::clone(&self.service);
        let stop = Arc::new(AtomicBool::new(false));
        let _stop_on_drop = StopOnDrop(Arc::clone(&stop));
        let worker_stop = Arc::clone(&stop);
        let refuser = self.refuser.clone();
        let target = self.cwd.join(&file);
        let handle = tokio::task::spawn_blocking(move || {
            if let Some(refuser) = &refuser {
                refuser.refuse(&target)?;
            }
            let (symbol, line, column) = position?;
            service.execute(
                action,
                &file,
                symbol.as_deref(),
                line,
                column,
                (query.as_deref(), new_name.as_deref()),
                &worker_stop,
            )
        });
        let answer = tokio::select! {
            () = cancel.cancelled() => {
                stop.store(true, Ordering::Relaxed);
                bail!(self.aborted.clone())
            }
            joined = handle => joined.map_err(|error| anyhow!("lsp query failed: {error}"))??,
        };
        Ok(text_result(self.cap(render(answer, references))))
    }

    fn cap(&self, mut text: String) -> String {
        if text.len() <= self.max_bytes {
            return text;
        }
        let mut end = self.max_bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(&format!(
            "\n\n[Output exceeded the {} byte limit and was cut; content is incomplete]",
            self.max_bytes
        ));
        text
    }
}

impl AgentTool for LspTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, _arguments: &JsonObject) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(self.query(args, cancel))
    }
}

fn definition() -> Tool {
    Tool {
        name: "lsp".to_owned(),
        description: "Ask a language server about code. definition, references, hover and rename are \
            answered at line and column when both are sent; one of the two alone is refused unless \
            symbol is sent, and symbol is looked up when no position is sent. line and column are 1-based. symbol is a \
            name, or name#N to pick the Nth match. symbols lists the outline of file. diagnostics \
            requests pull diagnostics. rename requires new_name and previews without writing. \
            workspace_symbols requires query and selects a server using file. A file in another git \
            checkout may be given by absolute path. Locations are relative to the working directory, \
            and absolute outside it.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["definition", "references", "hover", "symbols", "diagnostics", "rename", "workspace_symbols"],
                    "description": "What to look up.",
                },
                "file": {
                    "type": "string",
                    "description": "File the query is about, relative to the working directory, or an absolute path in another git checkout.",
                },
                "symbol": {
                    "type": "string",
                    "description": "Name of the symbol, or name#N for the Nth match.",
                },
                "line": {
                    "type": "integer",
                    "description": "1-based line of the position.",
                },
                "column": {
                    "type": "integer",
                    "description": "1-based column of the position.",
                },
                "query": {"type": "string", "description": "Workspace symbol search query."},
                "new_name": {"type": "string", "description": "New symbol name for a read-only rename preview."},
            },
            "required": ["action", "file"],
            "additionalProperties": false,
        }),
    }
}

fn parse_action(name: &str) -> Result<Action> {
    match name {
        "definition" => Ok(Action::Definition),
        "references" => Ok(Action::References),
        "hover" => Ok(Action::Hover),
        "symbols" => Ok(Action::Symbols),
        "diagnostics" => Ok(Action::Diagnostics),
        "rename" => Ok(Action::Rename),
        "workspace_symbols" => Ok(Action::WorkspaceSymbols),
        other => {
            bail!("Unknown lsp action: {other}")
        }
    }
}

// A string argument sent empty is absent, as the schema's placeholder for "not given".
fn non_empty_str(args: &JsonObject, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

// Positions are 1-based, so 0 is the placeholder for "not given" and reads as absent.
fn optional_u32(args: &JsonObject, key: &str) -> Result<Option<u32>> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let number = value
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .ok_or_else(|| anyhow!("lsp {key} must be a whole number"))?;
    Ok((number != 0).then_some(number))
}

fn position_target(
    action: &str,
    symbol: Option<String>,
    line: Option<u32>,
    column: Option<u32>,
) -> Result<(Option<String>, Option<u32>, Option<u32>)> {
    match (symbol, line, column) {
        // A position is exact and a symbol name is a lookup, so a call that sends both is answered
        // at the line and column it gave.
        (_, Some(line), Some(column)) => Ok((None, Some(line), Some(column))),
        // A lone line or column is refused only when there is no symbol to look up instead.
        (Some(symbol), _, _) => Ok((Some(symbol), None, None)),
        (None, Some(_), None) => bail!("lsp {action} needs column with line"),
        (None, None, Some(_)) => bail!("lsp {action} needs line with column"),
        (None, None, None) => bail!("lsp {action} needs symbol, or line and column"),
    }
}

fn render(answer: Answer, references: bool) -> String {
    match answer {
        Answer::Locations(locations) if locations.is_empty() => {
            if references {
                "no references found".to_owned()
            } else {
                "no definition found".to_owned()
            }
        }
        Answer::Locations(locations) => locations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        Answer::Hover(text) if text.trim().is_empty() => "no hover information".to_owned(),
        Answer::Hover(text) => text,
        Answer::Raw(value) => {
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| "null".to_owned())
        }
        Answer::Symbols(rows) if rows.is_empty() => "no symbols found".to_owned(),
        Answer::Symbols(rows) => rows
            .iter()
            .map(|row| {
                format!(
                    "{}{} {} {}",
                    "  ".repeat(row.depth),
                    row.at,
                    row.kind,
                    row.name
                )
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

