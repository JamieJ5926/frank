//! The model seam for the runner: a `StreamFn` that sends each call through the real provider
//! stack (`frank_ai::stream::stream`, which dispatches to the scripted provider), and the no-op
//! tool the tool scenario calls. Neither starts a thread or a child process.

use std::cell::Cell;
use std::rc::Rc;

use anyhow::Result;
use frank_ai::cache::CacheOptions;
use frank_ai::catalog::ModelRow;
use frank_ai::idle::IdleTimeout;
use frank_ai::provider::Endpoint;
use frank_agent::stream::StreamFn;
use frank_ai::stream::{StreamOptions, ThinkingBudgets};
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, ToolUpdate};
use frank_types::{
    AssistantMessage, AssistantMessageEvent, Context, JsonObject, Ledger, TextContent, ThinkingLevel,
    Tool, UserContent,
};
use serde_json::json;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub const TOOL_NAME: &str = "noop";

/// The in-flight state the runner samples. A request is in flight from the moment it enters the
/// provider until its reply ends, so `entered - replied` is the count of requests in flight.
#[derive(Debug, Clone, Copy, Default)]
pub struct Flight {
    pub entered: usize,
    pub replied: usize,
}

/// One agent's route to the provider. Each call bumps `flight.entered` before the provider's reply
/// pause, and `flight.replied` once the reply has ended.
pub struct Route {
    pub row: ModelRow,
    pub flight: Rc<watch::Sender<Flight>>,
    /// The largest stream event the adapter accepts (`--stream-event-max-bytes`).
    pub stream_event_max_bytes: usize,
}

impl StreamFn for Route {
    fn stream<'a>(
        &'a self,
        context: &'a Context,
        level: ThinkingLevel,
        cancel: &'a CancellationToken,
        ledger: &'a mut Ledger<'_>,
        on_event: &'a mut dyn FnMut(AssistantMessageEvent),
    ) -> BoxFuture<'a, Result<AssistantMessage>> {
        Box::pin(async move {
            self.flight.send_modify(|flight| flight.entered += 1);
            let reply = frank_ai::stream::stream(
                Endpoint {
                    row: &self.row,
                    account: None,
                },
                stream_options(self.stream_event_max_bytes),
                context,
                level,
                cancel,
                ledger,
                on_event,
            )
            .await;
            self.flight.send_modify(|flight| flight.replied += 1);
            reply
        })
    }
}

/// The request settings. The scripted provider ignores all of them; these are the values its own
/// tests pass, and the stream event cap, which the adapter checks before it reads any event.
fn stream_options(stream_event_max_bytes: usize) -> StreamOptions {
    StreamOptions {
        cache: CacheOptions {
            retention: None,
            message_window: 0,
        },
        idle: IdleTimeout::from_millis(0),
        stream_event_max_bytes,
        thinking: ThinkingBudgets::default(),
        json_object: false,
        fast_mode: false,
    }
}

/// A tool that takes no arguments and returns at once. It counts its calls into a counter the
/// whole step shares.
pub struct NoopTool {
    definition: Tool,
    calls: Rc<Cell<usize>>,
}

impl NoopTool {
    pub fn new(calls: Rc<Cell<usize>>) -> Self {
        Self {
            definition: Tool {
                name: TOOL_NAME.to_owned(),
                description: "Does nothing and returns at once.".to_owned(),
                parameters: json!({ "type": "object", "properties": {} }),
            },
            calls,
        }
    }
}

impl AgentTool for NoopTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        _args: &'a JsonObject,
        _cancel: &'a CancellationToken,
        _on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            self.calls.set(self.calls.get() + 1);
            Ok(AgentToolResult {
                content: vec![UserContent::Text(TextContent {
                    text: "ok".to_owned(),
                })],
                details: None,
                is_error: false,
                terminate: false,
            })
        })
    }
}
