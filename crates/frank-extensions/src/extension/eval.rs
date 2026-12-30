use std::sync::OnceLock;

use super::*;

/// The model-facing `eval` tool. It sends a cell to the kernel of its `language` as that kernel's
/// wire tool, with `timeout` as `timeoutSecs`. Lease, cancel, streaming and results are the
/// kernel's. A lazy language's kernel starts on its first cell.
pub(super) struct EvalTool {
    pub(super) definition: Tool,
    pub(super) kernels: Vec<(&'static str, KernelEntry)>,
    pub(super) root: Arc<str>,
    pub(super) registry: RcWeak<Registry>,
}

impl AgentTool for EvalTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn joins_offer(&self) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        // A caller with no steering channel (a hook) gets a steer token that never fires.
        let never = CancellationToken::new();
        let no_note = OnceLock::new();
        Box::pin(async move {
            self.execute_inner(
                call_id,
                args,
                CallSignals {
                    cancel,
                    steer: &never,
                    steer_note: &no_note,
                },
                on_update,
            )
            .await
        })
    }

    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, anyhow::Result<AgentToolResult>> {
        Box::pin(self.execute_inner(call_id, args, signals, on_update))
    }
}

impl EvalTool {
    /// One cell with both signals: a Ready kernel takes them through `execute_with`, and a
    /// lazy one runs them through the registry, which builds its kernel tool the same way.
    async fn execute_inner(
        &self,
        call_id: &str,
        args: &JsonObject,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
    ) -> anyhow::Result<AgentToolResult> {
        let language = args
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some((_, entry)) = self.kernels.iter().find(|(name, _)| *name == language) else {
            return Ok(AgentToolResult::error(format!(
                "eval has no connected kernel for language {language:?}"
            )));
        };
        let kernel_args = kernel_args(args);
        match entry {
            KernelEntry::Ready(kernel) => {
                kernel
                    .execute_with(call_id, &kernel_args, signals, on_update)
                    .await
            }
            KernelEntry::Lazy(piece) => {
                let Some(registry) = self.registry.upgrade() else {
                    return Ok(AgentToolResult::error(
                        "eval has no kernel: the session's extension registry is gone"
                            .to_owned(),
                    ));
                };
                registry
                    .run_kernel_cell(*piece, &self.root, call_id, &kernel_args, signals, on_update)
                    .await
            }
        }
    }
}

/// The model-facing description of `eval`: the cell model, the kernels, and the helpers both
/// install.
const EVAL_DESCRIPTION: &str = "Runs one cell in a persistent kernel for `language`. One cell per call. \
State persists per language. Helpers and kernel limits are in `docs://docs/tools.md#eval`.";

/// One language's kernel behind the `eval` tool: connected, or started by this cell.
pub(super) enum KernelEntry {
    Ready(Box<dyn AgentTool>),
    Lazy(Bundled),
}

/// The arguments one kernel wire tool takes: the cell, `reset`, and `timeout` as `timeoutSecs`.
fn kernel_args(args: &JsonObject) -> JsonObject {
    let mut kernel_args = JsonObject::new();
    for key in ["code", "reset"] {
        if let Some(value) = args.get(key) {
            kernel_args.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(secs) = args
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|secs| *secs > 0.0)
    {
        kernel_args.insert("timeoutSecs".to_owned(), json!(secs));
    }
    kernel_args
}

/// The `eval` definition, its `language` enum listing the connected kernels.
pub(super) fn eval_definition(languages: &[&str]) -> Tool {
    Tool {
        name: frank_tool_api::names::EVAL.as_str().to_owned(),
        description: EVAL_DESCRIPTION.to_owned(),
        parameters: json!({
            "type": "object",
            "properties": {
                "language": {
                    "type": "string",
                    "enum": languages,
                    "description": "`py` for Python, `js` for JavaScript.",
                },
                "code": {"type": "string", "description": "The cell to run."},
                "timeout": {
                    "type": "number",
                    "description": "Seconds the cell may run; 0 or omitted uses the kernel default.",
                },
                "reset": {
                    "type": "boolean",
                    "description": "Clear this language's state before the cell runs.",
                },
            },
            "required": ["language", "code"],
        }),
    }
}
