//! The tool definitions a request offers, split from the agent loop.

use frank_tool_trait::types::AgentTool;
use frank_types::{JsonObject, Tool};
use serde_json::{Map, Value, json};

/// The property added to every offered tool schema: the model says, in a few words, why the call
/// runs. `offered_definitions` adds it as a required string with no description, the name alone
/// saying what it is for; `strip_intent` takes it out of the arguments before the loop validates them
/// against the tool's own `parameters` and runs the tool.
pub const INTENT_FIELD: &str = "intent";

/// The tool definitions a request offers: the stored list when one is set, else every held tool
/// that is offered. The freeze stores this list less the loaded devices, so a resumed request matches
/// the stored one until its own run loads a device. Every offered schema carries the required
/// `intent` property, so each call the model makes says why it runs.
pub fn offered_definitions(
    tools: &[Box<dyn AgentTool>],
    offered: Option<&[Tool]>,
) -> Vec<frank_types::Tool> {
    let mut list = match offered {
        Some(offered) => {
            // A stored list is the freeze of an earlier request; a plain or device tool missing
            // from it joins it, while a direct MCP or extension tool does not.
            let mut list = offered.to_vec();
            for tool in tools.iter().filter(|tool| tool.offered() && tool.joins_offer()) {
                let definition = tool.offered_definition();
                if !list.iter().any(|known| known.name == definition.name) {
                    list.push(definition.clone());
                }
            }
            list
        }
        None => tools
            .iter()
            .filter(|tool| tool.offered())
            .map(|tool| tool.offered_definition().clone())
            .collect(),
    };
    for tool in &mut list {
        with_intent_field(tool);
    }
    list
}

/// The UTF-16 length of one definition serialised as a request offers it. It clones, so a caller
/// runs it when a tool list changes and keeps the result.
pub(crate) fn wire_units(tool: &Tool) -> usize {
    let mut tool = tool.clone();
    with_intent_field(&mut tool);
    serde_json::to_string(&tool).map_or(0, |json| json.encode_utf16().count())
}

/// The UTF-16 length of `offered_definitions(tools, offered)` serialised as one JSON array, without
/// building it. `held_units[i]` is the `wire_units` of `tools[i]`; `offered` carries the stored list
/// and the sum of its `wire_units`. `AgentTool::offered` can change mid-run, so it is read here.
pub(crate) fn offered_units(
    tools: &[Box<dyn AgentTool>],
    held_units: &[usize],
    offered: Option<(&[Tool], usize)>,
) -> usize {
    let (stored, mut units) = offered.unwrap_or((&[], 0));
    let mut count = stored.len();
    for (index, (tool, tool_units)) in tools.iter().zip(held_units).enumerate() {
        if !tool.offered() {
            continue;
        }
        if offered.is_some() {
            if !tool.joins_offer() {
                continue;
            }
            let name = &tool.definition().name;
            let listed = stored.iter().any(|known| &known.name == name)
                || tools[..index]
                    .iter()
                    .any(|earlier| earlier.offered() && earlier.joins_offer() && &earlier.definition().name == name);
            if listed {
                continue;
            }
        }
        units += tool_units;
        count += 1;
    }
    // The two brackets, and a comma between neighbours.
    units + 2 + count.saturating_sub(1)
}

/// Adds the required `intent` string to a tool's wire schema, unless the tool's own schema already
/// declares that property (then the tool owns it). A `parameters` that is not an object is left as
/// it is, and so is a `properties` that is present but not an object. A stored definition that
/// already carries the property is left as it is, so injecting twice changes nothing.
fn with_intent_field(tool: &mut Tool) {
    let Some(schema) = tool.parameters.as_object_mut() else {
        return;
    };
    match schema.get("properties") {
        Some(Value::Object(_)) => {}
        Some(Value::Null) | None => {
            schema.insert("properties".to_owned(), Value::Object(Map::new()));
        }
        Some(_) => return,
    }
    {
        let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
            return;
        };
        if properties.contains_key(INTENT_FIELD) {
            return;
        }
        properties.insert(
            INTENT_FIELD.to_owned(),
            json!({ "type": "string" }),
        );
    }
    match schema.get_mut("required") {
        Some(Value::Array(required)) => {
            if !required.iter().any(|key| key.as_str() == Some(INTENT_FIELD)) {
                required.push(Value::String(INTENT_FIELD.to_owned()));
            }
        }
        Some(Value::Null) | None => {
            schema.insert(
                "required".to_owned(),
                Value::Array(vec![Value::String(INTENT_FIELD.to_owned())]),
            );
        }
        Some(_) => {}
    }
}

/// Removes the injected `intent` from a call's arguments. The loop calls this before a tool's own
/// `prepare_arguments` and before the arguments are validated against `parameters`, so the model's
/// `intent` stays in the transcript and the events but never reaches a tool that did not declare it.
/// A tool whose own schema declares `intent` keeps it: that argument is the tool's.
pub fn strip_intent(parameters: &Value, arguments: &mut JsonObject) {
    let own = parameters
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|properties| properties.contains_key(INTENT_FIELD));
    if !own {
        arguments.remove(INTENT_FIELD);
    }
}
