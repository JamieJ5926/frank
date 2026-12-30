//! The computer tools as `AgentTool`s. Each holds the shared `ComputerHost` and the parser that
//! turns its arguments into the driver calls one call makes.

use crate::host::{ComputerHost, ComputerOutput};
use crate::protocol::{
    CLICK_TOOL, ComputerAction, ComputerError, KEY_TOOL, RUN_TOOL, SCREENSHOT_TOOL, SCROLL_TOOL,
    SET_VALUE_TOOL, SNAPSHOT_TOOL, TYPE_TOOL, WINDOWS_TOOL, click_schema, key_schema, parse_click,
    parse_key, parse_run, parse_screenshot, parse_scroll, parse_set_value, parse_snapshot,
    parse_type, parse_windows, run_schema, screenshot_schema, scroll_schema, set_value_schema,
    snapshot_schema, type_schema, windows_schema,
};
use anyhow::{Result, anyhow};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde_json::Value;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const SNAPSHOT_DESCRIPTION: &str =
    "Read a computer window's accessibility tree: its elements, their indices and labels";
const CLICK_DESCRIPTION: &str =
    "Click a computer window element by element_token, or window_id and element_index";
const TYPE_DESCRIPTION: &str =
    "Type into a computer window element by element_token, or window_id and element_index";
const WINDOWS_DESCRIPTION: &str =
    "List the desktop's windows and the display they sit on: pid and window_id to name a target";
const SCREENSHOT_DESCRIPTION: &str = "Capture a computer window and see it as an image";
const KEY_DESCRIPTION: &str =
    "Press one key, or modifiers and the key they hold, in a computer window";
const SCROLL_DESCRIPTION: &str = "Scroll a computer window or one of its elements";
const SET_VALUE_DESCRIPTION: &str = "Set the value of a computer window element";
const RUN_DESCRIPTION: &str = "Run several computer calls in order and answer with one result";

/// One tool call's driver calls, parsed from the arguments the model gave.
type Plan = fn(&Value) -> std::result::Result<Vec<ComputerAction>, ComputerError>;

/// Whether a tool call changes a window, which decides whether it runs beside other calls.
#[derive(Clone, Copy)]
enum Changes {
    /// Every call reads.
    Never,
    /// Every call sends input.
    Always,
    /// A call changes a window only when one of the steps it names does.
    Steps,
}

struct ComputerTool {
    host: Arc<ComputerHost>,
    definition: Tool,
    plan: Plan,
    changes: Changes,
}

impl AgentTool for ComputerTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn is_concurrency_safe(&self, arguments: &JsonObject) -> bool {
        match self.changes {
            Changes::Never => true,
            Changes::Always => false,
            // A sequence that cannot be parsed runs alone, so a malformed one never interleaves.
            Changes::Steps => match (self.plan)(&Value::Object(arguments.clone())) {
                Ok(plan) => plan.iter().all(|action| !action.mutates()),
                Err(_) => false,
            },
        }
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            let plan = (self.plan)(&Value::Object(args.clone())).map_err(to_error)?;
            let steps = plan.len();
            let mut content = Vec::new();
            for (index, action) in plan.iter().enumerate() {
                let output = tokio::select! {
                    output = self.host.drive(action) => output.map_err(|error| step_error(&plan, index, error))?,
                    () = cancel.cancelled() => {
                        return Err(anyhow!("{} call was cancelled", self.definition.name));
                    }
                };
                if steps > 1 {
                    content.push(UserContent::Text(TextContent {
                        text: format!("[{}] {}\n", index + 1, action.tool_name()),
                    }));
                }
                push(&mut content, output);
            }
            Ok(AgentToolResult {
                content,
                details: None,
                is_error: false,
                terminate: false,
            })
        })
    }
}

fn push(content: &mut Vec<UserContent>, output: ComputerOutput) {
    content.push(UserContent::Text(TextContent { text: output.text }));
    if let Some(image) = output.image {
        content.push(UserContent::Image(image));
    }
}

/// The driver's stderr can span lines; the tool error the model reads is one line.
fn to_error(error: ComputerError) -> anyhow::Error {
    anyhow!(error.0.replace(['\n', '\r'], " ").trim().to_owned())
}

/// A failure inside a sequence names the step it stopped at. A single call needs no step name.
fn step_error(plan: &[ComputerAction], index: usize, error: ComputerError) -> anyhow::Error {
    if plan.len() == 1 {
        return to_error(error);
    }
    to_error(ComputerError(format!(
        "step {} ({}): {}",
        index + 1,
        plan[index].tool_name(),
        error.0.replace(['\n', '\r'], " ").trim()
    )))
}

fn definition(name: &str, description: &str, parameters: Value) -> Tool {
    Tool {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters,
    }
}

fn tool(
    host: &Arc<ComputerHost>,
    definition: Tool,
    plan: Plan,
    changes: Changes,
) -> Box<dyn AgentTool> {
    Box::new(ComputerTool {
        host: Arc::clone(host),
        definition,
        plan,
        changes,
    })
}

fn snapshot_definition() -> Tool {
    definition(SNAPSHOT_TOOL, SNAPSHOT_DESCRIPTION, snapshot_schema())
}

fn click_definition() -> Tool {
    definition(CLICK_TOOL, CLICK_DESCRIPTION, click_schema())
}

fn type_definition() -> Tool {
    definition(TYPE_TOOL, TYPE_DESCRIPTION, type_schema())
}

fn windows_definition() -> Tool {
    definition(WINDOWS_TOOL, WINDOWS_DESCRIPTION, windows_schema())
}

fn screenshot_definition() -> Tool {
    definition(SCREENSHOT_TOOL, SCREENSHOT_DESCRIPTION, screenshot_schema())
}

fn key_definition() -> Tool {
    definition(KEY_TOOL, KEY_DESCRIPTION, key_schema())
}

fn scroll_definition() -> Tool {
    definition(SCROLL_TOOL, SCROLL_DESCRIPTION, scroll_schema())
}

fn set_value_definition() -> Tool {
    definition(SET_VALUE_TOOL, SET_VALUE_DESCRIPTION, set_value_schema())
}

fn run_definition() -> Tool {
    definition(RUN_TOOL, RUN_DESCRIPTION, run_schema())
}

pub fn snapshot_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(&host, snapshot_definition(), parse_snapshot, Changes::Never)
}

pub fn click_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(&host, click_definition(), parse_click, Changes::Always)
}

pub fn type_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(&host, type_definition(), parse_type, Changes::Always)
}

pub fn windows_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(&host, windows_definition(), parse_windows, Changes::Never)
}

pub fn screenshot_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(
        &host,
        screenshot_definition(),
        parse_screenshot,
        Changes::Never,
    )
}

pub fn key_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(&host, key_definition(), parse_key, Changes::Always)
}

pub fn scroll_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(&host, scroll_definition(), parse_scroll, Changes::Always)
}

pub fn set_value_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(
        &host,
        set_value_definition(),
        parse_set_value,
        Changes::Always,
    )
}

pub fn run_tool(host: Arc<ComputerHost>) -> Box<dyn AgentTool> {
    tool(&host, run_definition(), parse_run, Changes::Steps)
}
