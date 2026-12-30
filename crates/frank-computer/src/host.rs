//! Runs the cua driver as a child process, one call per action.
//!
//! Source: `crates/frank_computer/src/host.rs` (earlier Frank b134a9536). The `CUA_DRIVER_PATH`
//! read is gone: the driver path is the `computer.driverPath` setting, passed in by the caller.

use crate::protocol::{ComputerAction, ComputerError, DriverCall};
use frank_types::ImageContent;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

/// What the model receives from one tool call: the text it reads and, for a capture, the image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputerOutput {
    pub text: String,
    pub image: Option<ImageContent>,
}

/// The time bound one driver call runs under. The caller passes it in, as `CdpTimeouts` is passed to
/// the browser host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComputerTimeouts {
    /// How long one driver call may take to answer. The call's child is killed past it.
    pub call: Duration,
}

#[derive(Clone, Debug)]
pub struct ComputerHost {
    driver: PathBuf,
    timeouts: ComputerTimeouts,
}

impl ComputerHost {
    /// `timeouts` bounds each driver call.
    pub fn new(driver: impl Into<PathBuf>, timeouts: ComputerTimeouts) -> Self {
        Self {
            driver: driver.into(),
            timeouts,
        }
    }

    /// Runs every driver call `action` needs and returns what the model reads from them.
    pub async fn drive(&self, action: &ComputerAction) -> Result<ComputerOutput, ComputerError> {
        let mut replies = Vec::new();
        for call in action.calls() {
            replies.push(self.call(&call).await?);
        }
        render(action, &replies)
    }

    /// Runs one driver call and returns its stdout. A non-zero exit fails with its stderr, or its
    /// stdout when stderr is empty. A call that runs past the driver timeout fails, and its child is
    /// killed.
    async fn call(&self, call: &DriverCall) -> Result<String, ComputerError> {
        let output = timeout(
            self.timeouts.call,
            Command::new(&self.driver)
                .arg(call.tool)
                .arg(call.args.to_string())
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output(),
        )
        .await
        .map_err(|_| {
            ComputerError(format!(
                "the driver gave no reply within {} s",
                self.timeouts.call.as_secs_f32()
            ))
        })?
        .map_err(|e| ComputerError(e.to_string()))?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() {
            Ok(stdout)
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            Err(ComputerError(if stderr.is_empty() {
                stdout
            } else {
                stderr
            }))
        }
    }
}

/// Reads the driver's replies for `action` into the one result its tool returns. A capture's
/// image is split out of the reply, which keeps its base64 out of the text the model reads.
fn render(action: &ComputerAction, replies: &[String]) -> Result<ComputerOutput, ComputerError> {
    match action {
        ComputerAction::Screenshot { .. } => screenshot(replies.first().map_or("", String::as_str)),
        ComputerAction::Windows { .. } => windows(replies),
        _ => Ok(ComputerOutput {
            text: replies.concat(),
            image: None,
        }),
    }
}

fn reply(text: &str) -> Result<Value, ComputerError> {
    serde_json::from_str(text.trim())
        .map_err(|error| ComputerError(format!("the driver's reply was not JSON: {error}")))
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    text.push('\n');
    text
}

fn screenshot(text: &str) -> Result<ComputerOutput, ComputerError> {
    let mut state = reply(text)?;
    let data = state
        .get("screenshot_png_b64")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| ComputerError("the driver returned no screenshot".to_owned()))?;
    let mime_type = state
        .get("screenshot_mime_type")
        .and_then(Value::as_str)
        .unwrap_or("image/png")
        .to_owned();
    if let Some(state) = state.as_object_mut() {
        state.remove("screenshot_png_b64");
    }
    Ok(ComputerOutput {
        text: pretty(&state),
        image: Some(ImageContent { data, mime_type }),
    })
}

fn windows(replies: &[String]) -> Result<ComputerOutput, ComputerError> {
    let (Some(listing), Some(display)) = (replies.first(), replies.get(1)) else {
        return Err(ComputerError(
            "the driver answered with fewer replies than the call asked for".to_owned(),
        ));
    };
    let listing = reply(listing)?;
    let display = reply(display)?;
    let windows = listing
        .get("windows")
        .cloned()
        .ok_or_else(|| ComputerError("the driver listed no windows".to_owned()))?;
    Ok(ComputerOutput {
        text: pretty(&json!({ "display": display, "windows": windows })),
        image: None,
    })
}
