//! The `browser_session` tool surface: its name, description, action vocabulary, argument
//! parser and JSON schema.
//!
//! Source: old Frank b134a9536, crates/frank_browser/src/protocol.rs. The `browser_read` half of
//! that file (`READ_TOOL`, `READ_DESCRIPTION`, `read_schema`, `read_arguments`, `is_failure`,
//! `FAILURE_PREFIX`, `DEFAULT_MAX_BYTES`, `MAX_BYTES_CEILING`, `SERVER_NAME`) is gone: earlier Frank
//! serves `browser_read` from its bundled `assets/ext/browser/browser.ts` piece, so a second tool
//! of that name here would be a duplicate registration.

use serde_json::Value;

/// Named failures raised before or around a page action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserError(String);

impl BrowserError {
    /// The caller's arguments do not describe a valid action.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self(format!("invalid input: {}", message.into()))
    }

    /// The browser, its transport or the page refused the action.
    pub fn transport(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for BrowserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "browser: {}", self.0)
    }
}

impl std::error::Error for BrowserError {}

pub const SESSION_TOOL: &str = "browser_session";
pub const SESSION_DESCRIPTION: &str = "Open and control a headless browser page session.";

/// The tool the bundled TypeScript piece serves (`assets/ext/browser/browser.ts`, `TOOL_NAME`).
/// Frank has no native `browser_read`, so this constant is the one copy of the name the start gate
/// (`frank-extensions` `extension::wanted`) grants against.
pub const READ_TOOL: &str = "browser_read";

/// The full `browser_session` action vocabulary. The parser names this list in its unknown-action
/// error and the advertised schema lists the same names.
const SESSION_ACTIONS: [&str; 13] = [
    "tabs",
    "open",
    "navigate",
    "goto",
    "observe",
    "click",
    "type",
    "fill",
    "press",
    "screenshot",
    "evaluate",
    "extract",
    "close",
];

/// One parsed `browser_session` call. A tab is named by `name` or by its generated `id`; actions
/// that read or act default to the `main` tab.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SessionAction {
    Tabs,
    Open {
        name: Option<String>,
        url: Option<String>,
    },
    Navigate {
        name: Option<String>,
        id: Option<String>,
        url: String,
    },
    Goto {
        name: Option<String>,
        id: Option<String>,
        url: String,
    },
    Observe {
        name: Option<String>,
        id: Option<String>,
    },
    Click {
        id: Option<String>,
        name: Option<String>,
        selector: Option<String>,
        #[serde(rename = "ref")]
        reference: Option<String>,
    },
    Type {
        id: Option<String>,
        name: Option<String>,
        selector: Option<String>,
        #[serde(rename = "ref")]
        reference: Option<String>,
        text: String,
    },
    Fill {
        id: Option<String>,
        name: Option<String>,
        selector: Option<String>,
        #[serde(rename = "ref")]
        reference: Option<String>,
        value: String,
    },
    Press {
        id: Option<String>,
        name: Option<String>,
        selector: Option<String>,
        #[serde(rename = "ref")]
        reference: Option<String>,
        key: String,
    },
    Screenshot {
        name: Option<String>,
        id: Option<String>,
        path: Option<String>,
    },
    Evaluate {
        name: Option<String>,
        id: Option<String>,
        expression: String,
    },
    Extract {
        name: Option<String>,
        id: Option<String>,
    },
    Close {
        id: Option<String>,
        name: Option<String>,
    },
}

/// The JSON schema the model sees: every action name, plus the arguments the actions share.
pub fn session_schema() -> Value {
    serde_json::json!({
        "type":"object",
        "properties": {
            "action":{"type":"string","enum": SESSION_ACTIONS,
                "description":"What to do with the tab: tabs, open, navigate, goto, observe, click, type, fill, press, screenshot, evaluate, extract or close."},
            "id":{"type":"string",
                "description":"The generated id of the tab to act on, as the tabs action lists it."},
            "name":{"type":"string",
                "description":"The name of the tab to act on; actions that read or click default to the `main` tab."},
            "url":{"type":"string",
                "description":"The address to load, for open, navigate and goto."},
            "selector":{"type":"string",
                "description":"A CSS selector for the element to click, type into, fill or press a key on."},
            "ref":{"type":"string",
                "description":"The element reference the observe action printed, as an alternative to a CSS selector."},
            "text":{"type":"string",
                "description":"The text to type into the element, for the type action."},
            "value":{"type":"string",
                "description":"The value to set on the element at once, for the fill action."},
            "key":{"type":"string",
                "description":"The key to press on the element, for the press action, such as Enter."},
            "expression":{"type":"string",
                "description":"The JavaScript expression to run in the page, for the evaluate action."},
            "path":{"type":"string",
                "description":"Where to save the screenshot, for the screenshot action."}
        },
        "required":["action"]
    })
}

/// Parse one raw arguments object into an action.
///
/// Shape errors are raised here, during parsing, so a malformed call fails before any tab lookup
/// or browser work.
pub fn session_arguments(value: &Value) -> Result<SessionAction, BrowserError> {
    let action = value
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| BrowserError::invalid_input("browser_session requires an action"))?;
    // Name an unknown action ourselves: serde's own "unknown variant" error omits the tool name
    // the caller needs to see.
    if !SESSION_ACTIONS.contains(&action) {
        return Err(BrowserError::invalid_input(format!(
            "{SESSION_TOOL} unknown action {action:?}"
        )));
    }
    let parsed: SessionAction = serde_json::from_value(value.clone())
        .map_err(|err| BrowserError::invalid_input(err.to_string()))?;
    match &parsed {
        SessionAction::Click {
            reference,
            selector,
            ..
        } => validate_target("click", reference.as_deref(), selector.as_deref(), true)?,
        SessionAction::Type {
            reference,
            selector,
            ..
        } => validate_target("type", reference.as_deref(), selector.as_deref(), true)?,
        SessionAction::Fill {
            reference,
            selector,
            ..
        } => validate_target("fill", reference.as_deref(), selector.as_deref(), true)?,
        SessionAction::Press {
            reference,
            selector,
            ..
        } => validate_target("press", reference.as_deref(), selector.as_deref(), false)?,
        _ => {}
    }
    // Every action that carries a URL validates it the same way: the required `navigate`/`goto`
    // URLs and an `open` URL when one is given.
    let url_check = match &parsed {
        SessionAction::Navigate { url, .. } => Some(("navigate", url.as_str())),
        SessionAction::Goto { url, .. } => Some(("goto", url.as_str())),
        SessionAction::Open { url: Some(url), .. } => Some(("open", url.as_str())),
        _ => None,
    };
    if let Some((action, url)) = url_check
        && !is_http_url(url)
    {
        return Err(BrowserError::invalid_input(format!(
            "browser_session {action} requires an http(s) url, got {:?}",
            clip(url, 200)
        )));
    }
    Ok(parsed)
}

/// Reject a target that names both of `ref`/`selector`; when `require_one`, also reject neither.
///
/// `click`/`type`/`fill` require exactly one element target. `press` targets optionally: naming
/// both is ambiguous, naming neither presses the current focus.
fn validate_target(
    action: &str,
    reference: Option<&str>,
    selector: Option<&str>,
    require_one: bool,
) -> Result<(), BrowserError> {
    let both = reference.is_some() && selector.is_some();
    let neither = reference.is_none() && selector.is_none();
    if both || (require_one && neither) {
        return Err(BrowserError::invalid_input(format!(
            "{SESSION_TOOL} {action} requires exactly one of ref or selector"
        )));
    }
    Ok(())
}

fn is_http_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    match rest {
        None => false,
        Some(rest) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            !host.is_empty() && !url.contains(char::is_whitespace)
        }
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}
