//! The computer tools' names, arguments and driver invocations.
//!
//! Source: `crates/frank_computer/src/protocol.rs` (earlier Frank b134a9536) for the tool names,
//! the schemas and `ComputerAction`. The window, screenshot, key, scroll, set-value and run
//! actions are Frank's, on the driver tool names `cua-driver` publishes.

use serde_json::{Map, Value, json};
use std::fmt;

pub const SNAPSHOT_TOOL: &str = "computer_snapshot";
pub const CLICK_TOOL: &str = "computer_click";
pub const TYPE_TOOL: &str = "computer_type";
pub const WINDOWS_TOOL: &str = "computer_windows";
pub const SCREENSHOT_TOOL: &str = "computer_screenshot";
pub const KEY_TOOL: &str = "computer_key";
pub const SCROLL_TOOL: &str = "computer_scroll";
pub const SET_VALUE_TOOL: &str = "computer_set_value";
pub const RUN_TOOL: &str = "computer_run";

/// The tools a `computer_run` step may name, in the order the registry offers them. `computer_run`
/// is left out, so a sequence never nests.
pub const STEP_TOOLS: &[&str] = &[
    SNAPSHOT_TOOL,
    CLICK_TOOL,
    TYPE_TOOL,
    WINDOWS_TOOL,
    SCREENSHOT_TOOL,
    KEY_TOOL,
    SCROLL_TOOL,
    SET_VALUE_TOOL,
];

/// The keys `hotkey` and `press_key` take as modifiers.
const MODIFIERS: &[&str] = &[
    "cmd", "command", "shift", "option", "alt", "ctrl", "control", "fn",
];

/// What names one element of a window snapshot: the token the snapshot printed, or its index
/// together with the window the index came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElementTarget {
    Token(String),
    Index { window_id: u32, element_index: u32 },
}

impl ElementTarget {
    /// The arguments that address this element, beside the `pid` the action already carries.
    fn args(&self) -> Vec<(&'static str, Value)> {
        match self {
            Self::Token(token) => vec![("element_token", Value::String(token.clone()))],
            Self::Index {
                window_id,
                element_index,
            } => vec![
                ("window_id", json!(window_id)),
                ("element_index", json!(element_index)),
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

impl Direction {
    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "up" => Self::Up,
            "down" => Self::Down,
            "left" => Self::Left,
            "right" => Self::Right,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollBy {
    Line,
    Page,
}

impl ScrollBy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Line => "line",
            Self::Page => "page",
        }
    }
}

/// One call to the cua driver, with the arguments the model gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComputerAction {
    /// The window's accessibility tree, with no screenshot.
    Snapshot {
        pid: u32,
        window_id: u32,
        query: Option<String>,
        max_depth: Option<u32>,
        max_elements: Option<u32>,
    },
    Click {
        pid: u32,
        element: ElementTarget,
    },
    Type {
        pid: u32,
        /// `None` types into the window's focused element.
        element: Option<ElementTarget>,
        text: String,
    },
    /// The desktop's windows and the display they sit on.
    Windows {
        pid: Option<u32>,
        on_screen_only: bool,
    },
    /// The window as a PNG the model sees as an image.
    Screenshot {
        pid: u32,
        window_id: u32,
        max_dimension: Option<u32>,
    },
    /// One key, or a chord of modifiers and one key.
    Key {
        pid: u32,
        window_id: Option<u32>,
        keys: Vec<String>,
    },
    Scroll {
        pid: u32,
        direction: Direction,
        by: ScrollBy,
        amount: Option<u32>,
        element: Option<ElementTarget>,
    },
    SetValue {
        pid: u32,
        element: ElementTarget,
        value: String,
    },
}

/// One driver invocation: the subcommand and the JSON argument it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverCall {
    pub tool: &'static str,
    pub args: Value,
}

impl ComputerAction {
    /// The tool whose arguments produced this action.
    pub fn tool_name(&self) -> &'static str {
        match self {
            Self::Snapshot { .. } => SNAPSHOT_TOOL,
            Self::Click { .. } => CLICK_TOOL,
            Self::Type { .. } => TYPE_TOOL,
            Self::Windows { .. } => WINDOWS_TOOL,
            Self::Screenshot { .. } => SCREENSHOT_TOOL,
            Self::Key { .. } => KEY_TOOL,
            Self::Scroll { .. } => SCROLL_TOOL,
            Self::SetValue { .. } => SET_VALUE_TOOL,
        }
    }

    /// Whether the action changes a window. An action that does never runs beside another call.
    pub fn mutates(&self) -> bool {
        match self {
            Self::Snapshot { .. } | Self::Windows { .. } | Self::Screenshot { .. } => false,
            Self::Click { .. }
            | Self::Type { .. }
            | Self::Key { .. }
            | Self::Scroll { .. }
            | Self::SetValue { .. } => true,
        }
    }

    /// The driver invocations that carry out this action, in order.
    pub fn calls(&self) -> Vec<DriverCall> {
        match self {
            Self::Snapshot {
                pid,
                window_id,
                query,
                max_depth,
                max_elements,
            } => {
                let mut call_args = vec![
                    ("pid", json!(pid)),
                    ("window_id", json!(window_id)),
                    ("include_screenshot", json!(false)),
                ];
                call_args.extend(optional("query", query.as_deref().map(|q| json!(q))));
                call_args.extend(optional("max_depth", max_depth.map(|n| json!(n))));
                call_args.extend(optional("max_elements", max_elements.map(|n| json!(n))));
                vec![DriverCall {
                    tool: "get_window_state",
                    args: Value::Object(object(call_args)),
                }]
            }
            Self::Click { pid, element } => {
                let mut call_args = element.args();
                call_args.push(("pid", json!(pid)));
                vec![DriverCall {
                    tool: "click",
                    args: Value::Object(object(call_args)),
                }]
            }
            Self::Type { pid, element, text } => {
                let mut call_args = element.as_ref().map_or_else(Vec::new, ElementTarget::args);
                call_args.push(("pid", json!(pid)));
                call_args.push(("text", json!(text)));
                vec![DriverCall {
                    tool: "type_text",
                    args: Value::Object(object(call_args)),
                }]
            }
            Self::Windows {
                pid,
                on_screen_only,
            } => {
                let mut call_args = vec![("on_screen_only", json!(on_screen_only))];
                call_args.extend(optional("pid", pid.map(|pid| json!(pid))));
                vec![
                    DriverCall {
                        tool: "list_windows",
                        args: Value::Object(object(call_args)),
                    },
                    DriverCall {
                        tool: "get_screen_size",
                        args: Value::Object(Map::new()),
                    },
                ]
            }
            Self::Screenshot {
                pid,
                window_id,
                max_dimension,
            } => {
                let mut call_args = vec![
                    ("pid", json!(pid)),
                    ("window_id", json!(window_id)),
                    ("include_accessibility_tree", json!(false)),
                ];
                call_args.extend(optional("max_dimension", max_dimension.map(|n| json!(n))));
                vec![DriverCall {
                    tool: "get_window_state",
                    args: Value::Object(object(call_args)),
                }]
            }
            Self::Key {
                pid,
                window_id,
                keys,
            } => {
                let mut call_args = vec![("pid", json!(pid))];
                call_args.extend(optional("window_id", window_id.map(|id| json!(id))));
                let (tool, key_args) = match keys.as_slice() {
                    [key] => ("press_key", vec![("key", json!(key))]),
                    chord => ("hotkey", vec![("keys", json!(chord))]),
                };
                call_args.extend(key_args);
                vec![DriverCall {
                    tool,
                    args: Value::Object(object(call_args)),
                }]
            }
            Self::Scroll {
                pid,
                direction,
                by,
                amount,
                element,
            } => {
                let mut call_args = match element {
                    Some(element) => element.args(),
                    None => Vec::new(),
                };
                call_args.push(("pid", json!(pid)));
                call_args.push(("direction", json!(direction.as_str())));
                call_args.push(("by", json!(by.as_str())));
                call_args.extend(optional("amount", amount.map(|n| json!(n))));
                vec![DriverCall {
                    tool: "scroll",
                    args: Value::Object(object(call_args)),
                }]
            }
            Self::SetValue {
                pid,
                element,
                value,
            } => {
                let mut call_args = element.args();
                call_args.push(("pid", json!(pid)));
                call_args.push(("value", json!(value)));
                vec![DriverCall {
                    tool: "set_value",
                    args: Value::Object(object(call_args)),
                }]
            }
        }
    }
}

/// The `(key, value)` pair of an argument, when the call gave one.
fn optional(key: &'static str, value: Option<Value>) -> Vec<(&'static str, Value)> {
    value.map(|value| (key, value)).into_iter().collect()
}

/// Builds the argument object of one driver call.
fn object(entries: Vec<(&str, Value)>) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// A failed computer call. The message is the driver's stderr, or the reason it could not run.
#[derive(Debug)]
pub struct ComputerError(pub String);

impl fmt::Display for ComputerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ComputerError {}

fn number(v: &Value, key: &str) -> Result<u32, ComputerError> {
    v.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| ComputerError(format!("missing or invalid {key}")))
}

fn opt_number(v: &Value, key: &str) -> Result<Option<u32>, ComputerError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => number(v, key).map(Some),
    }
}

fn text(v: &Value, key: &str) -> Result<String, ComputerError> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ComputerError(format!("missing or invalid {key}")))
}

fn opt_text(v: &Value, key: &str) -> Result<Option<String>, ComputerError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => text(v, key).map(Some),
    }
}

fn opt_bool(v: &Value, key: &str) -> Result<bool, ComputerError> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| ComputerError(format!("missing or invalid {key}"))),
    }
}

fn is_modifier(key: &str) -> bool {
    MODIFIERS.contains(&key.to_ascii_lowercase().as_str())
}

/// The element a call names, from `element_token`, or from `window_id` and `element_index`.
fn element(v: &Value) -> Result<ElementTarget, ComputerError> {
    if v.get("element_token").is_some() {
        let token = text(v, "element_token")?;
        if token.is_empty() {
            return Err(ComputerError("missing or invalid element_token".to_owned()));
        }
        return Ok(ElementTarget::Token(token));
    }
    Ok(ElementTarget::Index {
        element_index: number(v, "element_index")?,
        window_id: number(v, "window_id")?,
    })
}

/// The element a call names, or none when it names no element.
fn opt_element(v: &Value) -> Result<Option<ElementTarget>, ComputerError> {
    if v.get("element_token").is_some() || v.get("element_index").is_some() {
        return element(v).map(Some);
    }
    Ok(None)
}

/// The key a call presses: one key, or modifiers and one key, in that order.
fn keys(v: &Value) -> Result<Vec<String>, ComputerError> {
    let missing = || ComputerError("missing or invalid keys".to_owned());
    let list = v
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(missing)?;
    let keys = list
        .iter()
        .map(|key| key.as_str().map(str::to_owned).ok_or_else(missing))
        .collect::<Result<Vec<_>, _>>()?;
    let Some((last, modifiers)) = keys.split_last() else {
        return Err(ComputerError("keys needs at least one key".to_owned()));
    };
    if !modifiers.iter().all(|key| is_modifier(key)) {
        return Err(ComputerError(
            "keys must be modifiers then one key, as in [\"cmd\", \"c\"]".to_owned(),
        ));
    }
    if is_modifier(last) {
        return Err(ComputerError(if modifiers.is_empty() {
            format!("keys needs a key beside its modifier, as in [\"{last}\", \"c\"]")
        } else {
            format!("keys must end with the key the modifiers hold, as in [\"{last}\", \"c\"]")
        }));
    }
    Ok(keys)
}

pub fn parse_snapshot(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    Ok(vec![ComputerAction::Snapshot {
        pid: number(v, "pid")?,
        window_id: number(v, "window_id")?,
        query: opt_text(v, "query")?,
        max_depth: opt_number(v, "max_depth")?,
        max_elements: opt_number(v, "max_elements")?,
    }])
}

pub fn parse_click(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    Ok(vec![ComputerAction::Click {
        pid: number(v, "pid")?,
        element: element(v)?,
    }])
}

pub fn parse_type(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    Ok(vec![ComputerAction::Type {
        pid: number(v, "pid")?,
        element: opt_element(v)?,
        text: text(v, "text")?,
    }])
}

pub fn parse_windows(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    Ok(vec![ComputerAction::Windows {
        pid: opt_number(v, "pid")?,
        on_screen_only: opt_bool(v, "on_screen_only")?,
    }])
}

pub fn parse_screenshot(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    Ok(vec![ComputerAction::Screenshot {
        pid: number(v, "pid")?,
        window_id: number(v, "window_id")?,
        max_dimension: opt_number(v, "max_dimension")?,
    }])
}

pub fn parse_key(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    Ok(vec![ComputerAction::Key {
        pid: number(v, "pid")?,
        window_id: opt_number(v, "window_id")?,
        keys: keys(v)?,
    }])
}

pub fn parse_scroll(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    let direction = text(v, "direction")?;
    let direction = Direction::parse(&direction).ok_or_else(|| {
        ComputerError(format!(
            "missing or invalid direction: {direction}, one of up, down, left, right"
        ))
    })?;
    let by = match v.get("by").and_then(Value::as_str) {
        None => ScrollBy::Line,
        Some("line") => ScrollBy::Line,
        Some("page") => ScrollBy::Page,
        Some(other) => {
            return Err(ComputerError(format!(
                "missing or invalid by: {other}, one of line, page"
            )));
        }
    };
    Ok(vec![ComputerAction::Scroll {
        pid: number(v, "pid")?,
        direction,
        by,
        amount: opt_number(v, "amount")?,
        element: opt_element(v)?,
    }])
}

pub fn parse_set_value(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    Ok(vec![ComputerAction::SetValue {
        pid: number(v, "pid")?,
        element: element(v)?,
        value: text(v, "value")?,
    }])
}

/// A `computer_run` call: its steps' actions, in order.
pub fn parse_run(v: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    let steps = v
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| ComputerError("missing or invalid steps".to_owned()))?;
    if steps.is_empty() {
        return Err(ComputerError("steps names no call".to_owned()));
    }
    let mut plan = Vec::with_capacity(steps.len());
    for (index, step) in steps.iter().enumerate() {
        let tool = text(step, "tool")
            .map_err(|error| ComputerError(format!("step {}: {error}", index + 1)))?;
        let step_args = step.get("args").unwrap_or(&Value::Null);
        let mut actions = parse_named(&tool, step_args)
            .map_err(|error| ComputerError(format!("step {} ({tool}): {error}", index + 1)))?;
        plan.append(&mut actions);
    }
    Ok(plan)
}

/// Parses the arguments of the tool a `computer_run` step names.
pub fn parse_named(tool: &str, args: &Value) -> Result<Vec<ComputerAction>, ComputerError> {
    match tool {
        SNAPSHOT_TOOL => parse_snapshot(args),
        CLICK_TOOL => parse_click(args),
        TYPE_TOOL => parse_type(args),
        WINDOWS_TOOL => parse_windows(args),
        SCREENSHOT_TOOL => parse_screenshot(args),
        KEY_TOOL => parse_key(args),
        SCROLL_TOOL => parse_scroll(args),
        SET_VALUE_TOOL => parse_set_value(args),
        other => Err(ComputerError(format!(
            "{other} is not a step a {RUN_TOOL} call runs"
        ))),
    }
}

pub fn snapshot_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pid": {"type": "integer", "description": "The process id of the app to snapshot."},
            "window_id": {"type": "integer", "description": "The window to snapshot, as computer_windows lists it."},
            "query": {"type": "string", "description": "Keep the rows that match this text, case-insensitively, and their ancestors."},
            "max_depth": {"type": "integer", "minimum": 1, "description": "How many levels of the element tree to include."},
            "max_elements": {"type": "integer", "minimum": 1, "description": "The most elements to include in the snapshot."}
        },
        "required": ["pid", "window_id"]
    })
}

pub fn click_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pid": {"type": "integer", "description": "The process id of the app that owns the element."},
            "element_token": {"type": "string", "description": "The token the last snapshot printed for the element. Names the window and index on its own."},
            "window_id": {"type": "integer", "description": "The window the element_index came from, in the snapshot that named it."},
            "element_index": {"type": "integer", "description": "The element's index in the last snapshot of its window."}
        },
        "required": ["pid"]
    })
}

pub fn type_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pid": {"type": "integer", "description": "The process id of the app to type into."},
            "element_token": {"type": "string", "description": "The token the last snapshot printed for the element. Names the window and index on its own. Left out, the text goes to the window's focused element."},
            "window_id": {"type": "integer", "description": "The window the element_index came from, in the snapshot that named it."},
            "element_index": {"type": "integer", "description": "The element's index in the last snapshot of its window."},
            "text": {"type": "string", "description": "The text to type."}
        },
        "required": ["pid", "text"]
    })
}

pub fn windows_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pid": {"type": "integer", "description": "List only the windows of this process id. Left out, the windows of every app are listed."},
            "on_screen_only": {"type": "boolean", "description": "Leave out the windows that are not on the current Space."}
        }
    })
}

pub fn screenshot_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pid": {"type": "integer", "description": "The process id of the app whose window to capture."},
            "window_id": {"type": "integer", "description": "The window to capture, as computer_windows lists it."},
            "max_dimension": {"type": "integer", "minimum": 1, "description": "Cap the image's long edge in pixels."}
        },
        "required": ["pid", "window_id"]
    })
}

pub fn key_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pid": {"type": "integer", "description": "The process id of the app to press the keys in."},
            "window_id": {"type": "integer", "description": "The window to press the keys in, as computer_windows lists it."},
            "keys": {
                "type": "array",
                "items": {"type": "string"},
                "minItems": 1,
                "description": "One key such as \"escape\" or \"return\", or modifiers then the key they hold, such as [\"cmd\", \"shift\", \"4\"]."
            }
        },
        "required": ["pid", "keys"]
    })
}

pub fn scroll_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pid": {"type": "integer", "description": "The process id of the app to scroll."},
            "direction": {"type": "string", "enum": ["up", "down", "left", "right"], "description": "The way to scroll: up, down, left or right."},
            "by": {"type": "string", "enum": ["line", "page"], "description": "The unit amount counts in, a line or a page. Left out, it is a line."},
            "amount": {"type": "integer", "minimum": 1, "maximum": 50, "description": "How many lines or pages to scroll, from 1 to 50. Left out, the driver's default applies."},
            "element_token": {"type": "string", "description": "Scroll the element the token names instead of the focused region."},
            "window_id": {"type": "integer", "description": "The window the element_index came from, in the snapshot that named it."},
            "element_index": {"type": "integer", "description": "Scroll the element at this index in the last snapshot of its window instead of the focused region."}
        },
        "required": ["pid", "direction"]
    })
}

pub fn set_value_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pid": {"type": "integer", "description": "The process id of the app whose element to set."},
            "value": {"type": "string", "description": "The text to set as the element's value."},
            "element_token": {"type": "string", "description": "The token the last snapshot printed for the element. Names the window and index on its own."},
            "window_id": {"type": "integer", "description": "The window the element_index came from, in the snapshot that named it."},
            "element_index": {"type": "integer", "description": "The element's index in the last snapshot of its window."}
        },
        "required": ["pid", "value"]
    })
}

pub fn run_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "steps": {
                "type": "array", "description": "The calls to run in order. Each names a tool and that tool's arguments.",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "properties": {
                        "tool": {"type": "string", "enum": STEP_TOOLS},
                        "args": {"type": "object", "description": "The arguments that tool takes on its own."}
                    },
                    "required": ["tool"]
                }
            }
        },
        "required": ["steps"]
    })
}
