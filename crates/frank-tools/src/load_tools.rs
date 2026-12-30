//! `load_tools`: brings the schemas of deferred tools (`tools.lazy`) into the offered list. A deferred
//! tool stays callable by name and listed in the prompt with its summary. Outside a lane
//! `load_tools` makes its schema part of every request from the next one on, so the model calls it
//! like an eager tool; in a lane it returns the tool's docs and schema as its answer instead.
//! Source: none (new code)

use std::future::ready;
use std::rc::Rc;

use anyhow::Result;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::device::Devices;

pub const NAME: &str = "load_tools";
pub const PROMPT_SNIPPET: &str = "Bring a deferred tool's schema into the offered list";

const DESCRIPTION: &str = "Offer deferred `(device)` tools' schemas from the next request on. A direct call works unloaded, but its arguments are unknown until then.";

pub struct LoadTools {
    definition: Tool,
    devices: Rc<Devices>,
}

impl LoadTools {
    pub fn new(devices: Rc<Devices>) -> Self {
        Self {
            definition: Tool {
                name: NAME.to_owned(),
                description: DESCRIPTION.to_owned(),
                parameters: parameters(),
            },
            devices,
        }
    }

    fn run(&self, args: &JsonObject) -> Result<AgentToolResult> {
        let Args { names } = Args::deserialize(args)?;
        let (loaded, unknown) = self.devices.load(&names);
        let mut text = String::new();
        if names.is_empty() {
            text.push_str(&format!(
                "No names given. Deferred: {}.",
                self.devices.names().join(", ")
            ));
        }
        if !loaded.is_empty() {
            // A changed tools list rewrites the prompt cache and invalidates thinking signed under
            // the old list, so a lane gets the docs in the answer and its list stays as it is.
            if self.devices.is_lane() {
                let docs: Vec<String> = loaded
                    .iter()
                    .filter_map(|name| self.devices.get(name))
                    .map(|device| device.docs())
                    .collect();
                text.push_str(&docs.join("\n\n"));
            } else {
                text.push_str(&format!(
                    "Loaded {}. Their schemas are offered from the next request.",
                    loaded.join(", ")
                ));
            }
        }
        if !unknown.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!(
                "No deferred tool named {}. Deferred: {}.",
                unknown.join(", "),
                self.devices.names().join(", ")
            ));
        }
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: None,
            is_error: loaded.is_empty(),
            terminate: false,
        })
    }
}

#[derive(Deserialize)]
struct Args {
    names: Vec<String>,
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "names": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Deferred tool names"
            }
        },
        "required": ["names"]
    })
}

impl AgentTool for LoadTools {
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
        Box::pin(ready(self.run(args)))
    }
}
