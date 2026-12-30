//! The `browser_session` tool: a thin adapter over [`BrowserHost::session`].
//!
//! Source: new in earlier Frank. Old Frank's crates/frank_browser/src/host.rs registered the same
//! dispatch into its registry; earlier Frank hands out one [`AgentTool`] instead, so this
//! module owns the definition, the argument parse and the result shape and nothing else.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{JsonObject, TextContent, Tool, UserContent};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::host::BrowserHost;
use crate::protocol::{
    SESSION_DESCRIPTION, SESSION_TOOL, SessionAction, session_arguments, session_schema,
};

/// Build the `browser_session` tool for `host`. A relative screenshot path is saved under `cwd`,
/// the session's working directory.
pub fn session_tool(host: Arc<BrowserHost>, cwd: PathBuf) -> Box<dyn AgentTool> {
    Box::new(SessionTool {
        host,
        cwd,
        definition: Tool {
            name: SESSION_TOOL.to_owned(),
            description: SESSION_DESCRIPTION.to_owned(),
            parameters: session_schema(),
        },
    })
}

struct SessionTool {
    host: Arc<BrowserHost>,
    cwd: PathBuf,
    definition: Tool,
}

impl SessionTool {
    async fn run(&self, args: &JsonObject) -> Result<AgentToolResult> {
        let mut action = session_arguments(&Value::Object(args.clone()))?;
        if let SessionAction::Screenshot {
            path: Some(path), ..
        } = &mut action
        {
            *path = screenshot_path(&self.cwd, path)?;
        }
        let text = self.host.session(action).await?;
        Ok(AgentToolResult {
            content: vec![UserContent::Text(TextContent { text })],
            details: None,
            is_error: false,
            terminate: false,
        })
    }
}

/// Resolve a screenshot path against the session directory `cwd`. A path that is absolute, has a
/// `..` component, names a symlink, or whose parent directory (symlinks followed) lies outside `cwd`
/// is refused, so the write never leaves the session directory.
fn screenshot_path(cwd: &Path, path: &str) -> Result<String> {
    let refused = || {
        anyhow::anyhow!(
            "screenshot path {path:?} must stay inside the session directory {}",
            cwd.display()
        )
    };
    let given = Path::new(path);
    if given.is_absolute() || given.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(refused());
    }
    let joined = cwd.join(given);
    if joined
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err(refused());
    }
    let parent = joined.parent().unwrap_or(cwd).canonicalize()?;
    if !parent.starts_with(cwd.canonicalize()?) {
        return Err(refused());
    }
    Ok(joined.to_string_lossy().into_owned())
}

impl AgentTool for SessionTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    /// Every action drives a page and most of them mutate it, so a batch never runs one of these
    /// beside another call.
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
        Box::pin(self.run(args))
    }
}
