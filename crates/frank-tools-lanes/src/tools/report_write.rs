//! The `report_write` tool: saves a markdown report under `lanes.reportDir` as `<reportDir>/<name>/report.md`
//! and replies with the path it wrote. The name is one folder level, so a name that would leave the report
//! folder is refused. Offered only when `lanes.reportDir` is set.

use std::future::ready;
use std::io::Write;

use anyhow::{Result, anyhow, bail};
use frank_settings::{Settings, lanes::LanesSettings};
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, ToolName, UserContent};
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::host::LaneHost;

pub const NAME: ToolName = ToolName::new("report_write");
const SNIPPET: &str = "Write a markdown report under the report folder and reply with its path";
const FILE: &str = "report.md";
const DEFAULT_NAME: &str = "report";

pub fn entry<C: AsRef<Settings>, H: LaneHost>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C: AsRef<Settings>, H: LaneHost>(
    env: &ToolEnv<'_, C, H>,
) -> anyhow::Result<Option<ToolDefinition>> {
    let settings: &Settings = env.config.as_ref();
    let report_dir = settings.get::<LanesSettings>().report_dir.clone();
    if report_dir.is_empty() {
        return Ok(None);
    }
    Ok(Some(ToolDefinition {
        tool: Box::new(ReportWriteTool {
            report_dir,
            definition: definition(),
        }),
        prompt_snippet: Some(SNIPPET),
    }))
}

pub struct ReportWriteTool {
    report_dir: String,
    definition: Tool,
}

#[derive(Deserialize)]
struct Args {
    report: String,
    #[serde(default)]
    name: Option<String>,
}

impl ReportWriteTool {
    fn run(&self, args: &JsonObject) -> Result<String> {
        let args: Args = serde_json::from_value(serde_json::Value::Object(args.clone()))?;
        let folder = folder_name(args.name.as_deref().unwrap_or(DEFAULT_NAME))?;
        let dir = frank_fs::path_utils::expand_tilde(&self.report_dir)
            .map_err(|error| anyhow!("lanes.reportDir {}: {error}", self.report_dir))?;
        let folder = dir.join(folder);
        std::fs::create_dir_all(&folder).map_err(|error| anyhow!("{}: {error}", folder.display()))?;
        let path = folder.join(FILE);
        // `create_new` makes the existence check and the create one step: an existing report is never overwritten.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    anyhow!("{} already exists; a repeat write needs a new name", path.display())
                }
                _ => anyhow!("{}: {error}", path.display()),
            })?;
        file.write_all(args.report.as_bytes())
            .map_err(|error| anyhow!("{}: {error}", path.display()))?;
        Ok(format!("wrote {}", path.display()))
    }
}

/// `name` as one folder name: characters outside `[A-Za-z0-9._-]` become `-`, and a name that is
/// empty or starts with `.` (so `.` and `..`) is refused.
fn folder_name(name: &str) -> Result<String> {
    let slug: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' })
        .collect();
    if slug.is_empty() || slug.starts_with('.') {
        bail!("report name {name:?} is not a folder name");
    }
    Ok(slug)
}

fn text_result(text: String, is_error: bool) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContent::Text(TextContent { text })],
        details: None,
        is_error,
        terminate: false,
    }
}

impl AgentTool for ReportWriteTool {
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
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(ready(Ok(match self.run(args) {
            Ok(text) => text_result(text, false),
            Err(error) => text_result(format!("error: {error}"), true),
        })))
    }
}

fn definition() -> Tool {
    Tool {
        name: NAME.as_str().to_owned(),
        description: "Write a markdown report file under the report folder (`lanes.reportDir`) at `<name>/report.md`, and refusing a name whose `report.md` already exists, so a repeat write needs a new name. `report` is the markdown text. `name` is one folder name (default `report`); characters outside letters, digits, `.`, `_` and `-` become `-`. The reply is the path written.".to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "report": {"type": "string", "description": "The report, as markdown."},
                "name": {"type": "string", "description": "The folder name under the report folder; default `report`."},
            },
            "required": ["report"],
        }),
    }
}
