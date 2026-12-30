//! The `browser_session` tool's name and the wrapper around it. The tool itself is built by
//! `frank_browser`; the wrapper checks a screenshot's path and marks page text as untrusted.

use frank_types::ToolName;

pub const NAME: ToolName = ToolName::new("browser_session");

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use frank_tool_api::api::{Card, ToolDefinition, ToolEntry, ToolEnv};
use frank_tool_api::path_refusal::PathRefusal;
use frank_tool_api::untrusted;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_types::{JsonObject, Tool, UserContent};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub fn entry<C, H>() -> ToolEntry<C, H> {
    ToolEntry {
        name: NAME,
        build: build::<C, H>,
        read_only: false,
        card: Card::NONE,
    }
}

fn build<C, H>(env: &ToolEnv<'_, C, H>) -> anyhow::Result<Option<ToolDefinition>> {
    let Some(host) = env.host.handles.get::<frank_browser::BrowserHost>() else {
        return Ok(None);
    };
    let refuser = env
        .host
        .handles
        .get::<Arc<dyn PathRefusal + Send + Sync>>()
        .map(|refuser| Arc::clone(&*refuser));
    Ok(Some(ToolDefinition {
        tool: Box::new(GuardedSession {
            inner: frank_browser::tool::session_tool(host, env.cwd.to_path_buf()),
            refuser,
        }),
        prompt_snippet: None,
    }))
}

/// `browser_session` with a screenshot's `path` checked against the session index before the tool
/// runs, and page text in the finished result marked as untrusted. frank-browser writes that path
/// itself and cannot depend on the index, so the check sits where the path arrives.
struct GuardedSession {
    inner: Box<dyn AgentTool>,
    refuser: Option<Arc<dyn PathRefusal + Send + Sync>>,
}

impl GuardedSession {
    /// Refuses a screenshot whose `path` names the index. frank-browser writes `path` as given, so a
    /// relative one lands under the process's working directory.
    fn check(&self, args: &JsonObject) -> anyhow::Result<()> {
        if args.get("action").and_then(Value::as_str) != Some("screenshot") {
            return Ok(());
        }
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            return Ok(());
        };
        let path = std::env::current_dir()?.join(path);
        match self.refuser.as_ref() {
            Some(refuser) => refuser.refuse(&path),
            None => Ok(()),
        }
    }
}

impl AgentTool for GuardedSession {
    fn definition(&self) -> &Tool {
        self.inner.definition()
    }

    fn offered_definition(&self) -> &Tool {
        self.inner.offered_definition()
    }

    fn offered(&self) -> bool {
        self.inner.offered()
    }

    fn prepare_arguments(&self, args: JsonObject) -> JsonObject {
        self.inner.prepare_arguments(args)
    }

    fn is_concurrency_safe(&self, arguments: &JsonObject) -> bool {
        self.inner.is_concurrency_safe(arguments)
    }

    fn timeout(&self) -> Option<Duration> {
        self.inner.timeout()
    }

    fn interruptible(&self, arguments: &JsonObject) -> bool {
        self.inner.interruptible(arguments)
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        if let Err(err) = self.check(args) {
            return Box::pin(async move { Err(err) });
        }
        marked(args, self.inner.execute(call_id, args, cancel, on_update))
    }

    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        if let Err(err) = self.check(args) {
            return Box::pin(async move { Err(err) });
        }
        marked(
            args,
            self.inner.execute_with(call_id, args, signals, on_update),
        )
    }
}

/// The label on every block of page text.
const SOURCE: &str = "browser page";

/// The errors whose tail is exception data or a URL the page chose. `BrowserError` displays each
/// behind `browser: `.
const PAGE_ERRORS: [&str; 7] = [
    "browser: page evaluation failed: ",
    "browser: click failed: ",
    "browser: type failed: ",
    "browser: fill failed: ",
    "browser: press failed: ",
    "browser: selector lookup failed: ",
    "browser: navigation failed: ",
];

/// `run` with the page text in its outcome marked; both execute paths finish here.
fn marked<'a>(
    args: &'a JsonObject,
    run: BoxFuture<'a, Result<AgentToolResult>>,
) -> BoxFuture<'a, Result<AgentToolResult>> {
    Box::pin(async move {
        match run.await {
            Ok(mut result) => {
                let action = args.get("action").and_then(Value::as_str);
                for content in &mut result.content {
                    if let UserContent::Text(block) = content
                        && let Some(text) = mark_text(action.unwrap_or_default(), &block.text)
                    {
                        block.text = text;
                    }
                }
                Ok(result)
            }
            Err(err) => Err(match mark_error(&err.to_string()) {
                Some(message) => anyhow::Error::msg(message),
                None => err,
            }),
        }
    })
}

/// A successful `action`'s text with its page part wrapped, or `None` when it holds no page text.
/// A missing Frank lead-in wraps the whole text.
fn mark_text(action: &str, text: &str) -> Option<String> {
    let start = match action {
        "extract" => 0,
        "observe" => text.find('\n').map_or(0, |end| end + 1),
        "evaluate" => text
            .strip_prefix("evaluated to ")
            .map_or(0, |value| text.len() - value.len()),
        _ => return None,
    };
    Some(wrap_from(text, start))
}

/// A failure's message with its page-controlled tail wrapped, or `None` when it has none.
fn mark_error(message: &str) -> Option<String> {
    PAGE_ERRORS
        .iter()
        .find(|prefix| message.starts_with(**prefix))
        .map(|prefix| wrap_from(message, prefix.len()))
}

/// `text` with everything from byte `start` inside the untrusted block.
fn wrap_from(text: &str, start: usize) -> String {
    let (frank, page) = text.split_at(start);
    format!("{frank}{}", untrusted::wrap(SOURCE, page))
}
