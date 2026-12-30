//! What the tool definitions cost a request: the JSON a provider sends for one tool, the whole
//! list's bytes, and its exact token count. `frank role show <seat> --loaded` prints the sum as
//! its `tool_schemas` row, so the number in the panel is the number this module counts.
//!
//! A definition whose tool is a device (`offered()` is false) is left out: the model is not sent
//! its schema, so it costs nothing until a `read fr://<name>` or a call asks for it.

use frank_types::Tool;

use crate::api::ToolDefinition;
use frank_fmt::tokens::count_tokens_exact;

/// The JSON body a request carries for `definitions`: one `{"name","description","parameters"}`
/// object per tool the model is offered, compact and in the order the run lists them.
pub fn wire_json(definitions: &[ToolDefinition]) -> String {
    serde_json::to_string(&offered(definitions)).unwrap_or_default()
}

/// The exact token count of [`wire_json`].
pub fn tokens(definitions: &[ToolDefinition]) -> usize {
    count_tokens_exact(&wire_json(definitions))
}

/// One row per offered tool: its name, the bytes of its own JSON object, and the exact count.
pub fn per_tool(definitions: &[ToolDefinition]) -> Vec<(&str, usize, usize)> {
    offered(definitions)
        .into_iter()
        .map(|tool| {
            let json = serde_json::to_string(tool).unwrap_or_default();
            let tokens = count_tokens_exact(&json);
            (tool.name.as_str(), json.len(), tokens)
        })
        .collect()
}

/// The definitions the model is offered, in list order.
fn offered(definitions: &[ToolDefinition]) -> Vec<&Tool> {
    definitions
        .iter()
        .filter(|definition| definition.tool.offered())
        .map(|definition| definition.tool.definition())
        .collect()
}
