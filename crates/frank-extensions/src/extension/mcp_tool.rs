//! The MCP tool bridge: each `direct` tool of a connected server becomes an `AgentTool` named
//! `mcp__<server>__<tool>`. Port of pi's `extensions/mcp/tools.ts` at pi-mono 746d995. Cut:
//! `structuredContent` and annotation hints.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::Duration;

use anyhow::{Result, anyhow};
use base64::Engine as _;
use frank_tool_trait::types::{AgentTool, AgentToolResult, BoxFuture, CallSignals, ToolUpdate};
use frank_ext_wire::ext::{META_SESSION_ID, META_TOOL_CALL_ID};
use frank_types::{ImageContent, JsonObject, TextContent, Tool, UserContent, fnv1a_32};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::{Extension, KernelLease, Origin};
use frank_config::app::McpConfig;
use frank_mcp::mcp::Connected;
use frank_mcp::mcp::lock;
use frank_mcp::mcp::client::{CallFailure, CallPolicy, McpClient, McpToolDef, Progress};
use frank_mcp::mcp::config::{McpExposure, McpServerConfig};
use frank_fmt::truncate::{format_size, truncate_middle};

/// `mcp__<server>__<tool>` with every character outside `[A-Za-z0-9_]` replaced by `_`, one per
/// UTF-16 unit as JS counts them, so the length limit means the same as pi's. A name over
/// `max_len`, or one already in `used`, ends in `_` and 8 hex digits of FNV-1a over
/// `server\0tool`, so two tools that sanitize to the same name stay distinct.
pub fn tool_name(server: &str, tool: &str, max_len: usize, used: &mut HashSet<String>) -> String {
    let name: String = format!("mcp__{server}__{tool}")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c.to_string()
            } else {
                "_".repeat(c.len_utf16())
            }
        })
        .collect();
    let name = if name.len() <= max_len && !used.contains(&name) {
        name
    } else {
        let hash = format!("{:08x}", fnv1a_32(format!("{server}\0{tool}").as_bytes()));
        let keep = name.len().min(max_len.saturating_sub(hash.len() + 1));
        format!("{}_{hash}", &name[..keep])
    };
    used.insert(name.clone());
    name
}

/// Who wrote a server's text: `Frank` is a server Frank ships and starts itself
/// (`Origin::Piece`), `Outside` one the user configured in mcp.json, with or without a `frank`
/// object. Never decided by name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Speaker {
    Frank,
    Outside,
}

/// `text` as it reaches the model: an outside server's text is fenced as untrusted data. Call it
/// last, after any cut or join.
fn mark(speaker: Speaker, server: &str, text: String) -> String {
    match speaker {
        Speaker::Frank => text,
        Speaker::Outside => frank_tool_api::untrusted::wrap(&format!("MCP server {server}"), &text),
    }
}

/// One `direct` tool of a connected server. Holds the client weakly: the server is owned by
/// `McpServers`, which stops it when the run ends. Its server is a user's row, so its results and
/// failure messages are `Speaker::Outside`.
pub struct McpTool {
    definition: Tool,
    server: String,
    client: Weak<McpClient>,
    remote_name: String,
    output_max_bytes: usize,
    /// The `[bash]` spill directory (`tools::spill::spill_dir`). Truncated text and binary resources
    /// land here as spill handles, never under `std::env::temp_dir()`.
    spill_dir: PathBuf,
}

impl AgentTool for McpTool {
    fn definition(&self) -> &Tool {
        &self.definition
    }

    fn joins_offer(&self) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        _call_id: &'a str,
        args: &'a JsonObject,
        cancel: &'a CancellationToken,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            let Some(client) = self.client.upgrade() else {
                return Ok(AgentToolResult::error(format!(
                    "MCP server {} is closed",
                    self.server
                )));
            };
            let arguments = Value::Object(args.clone());
            let answer = drive(
                |progress| client.call_tool(&self.remote_name, arguments, progress, cancel),
                on_update,
            )
            .await;
            let raw =
                answer.map_err(|error| anyhow!(mark(Speaker::Outside, &self.server, error)))?;
            Ok(convert_result(
                Speaker::Outside,
                &self.server,
                &self.remote_name,
                &raw,
                self.output_max_bytes,
                &self.spill_dir,
            )
            .await)
        })
    }
}

/// One `McpTool` per tool of `client` whose exposure is `direct`. A `hidden` tool is never
/// declared to the model.
pub fn direct_tools(
    server_name: &str,
    config: &McpServerConfig,
    client: &Arc<McpClient>,
    max_name_len: usize,
    output_max_bytes: usize,
    spill_dir: &std::path::Path,
    used: &mut HashSet<String>,
) -> Vec<Box<dyn AgentTool>> {
    client
        .tools()
        .iter()
        .filter(|tool| config.exposure_of(&tool.name) == McpExposure::Direct)
        .map(|tool| {
            let definition = Tool {
                name: tool_name(server_name, &tool.name, max_name_len, used),
                description: description(server_name, tool),
                parameters: parameters(&tool.input_schema),
            };
            Box::new(McpTool {
                definition,
                server: server_name.to_owned(),
                client: Arc::downgrade(client),
                remote_name: tool.name.clone(),
                output_max_bytes,
                spill_dir: spill_dir.to_path_buf(),
            }) as Box<dyn AgentTool>
        })
        .collect()
}

/// One direct tool per tool of every server in `servers`, sharing one set of tool names. Frank
/// rows contribute no direct tools: their tools reach the agent through the extension registry.
pub fn direct_tools_of(
    servers: &[Connected],
    app: &McpConfig,
    spill_dir: &std::path::Path,
) -> Vec<Box<dyn AgentTool>> {
    let mut used = HashSet::new();
    servers
        .iter()
        .filter(|server| server.frank.is_none())
        .flat_map(|server| {
            direct_tools(
                &server.name,
                &server.config,
                &server.client,
                app.max_tool_name_length,
                app.output_max_bytes,
                spill_dir,
                &mut used,
            )
        })
        .collect()
}

fn description(server: &str, tool: &McpToolDef) -> String {
    tool.description
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .or_else(|| tool.title.as_deref().filter(|title| !title.is_empty()))
        .map_or_else(
            || format!("MCP tool {} from server {server}", tool.name),
            str::to_owned,
        )
}

/// Tool input schemas must be objects: a missing `type` or `properties` gets pi's defaults.
fn parameters(schema: &Value) -> Value {
    let mut object = match schema {
        Value::Object(object) => object.clone(),
        _ => Map::new(),
    };
    object.entry("type").or_insert_with(|| json!("object"));
    object.entry("properties").or_insert_with(|| json!({}));
    Value::Object(object)
}

/// One model-facing block of a converted result, in the order the server sent it.
enum Part {
    /// The server's text.
    Text(String),
    /// A line Frank writes itself, never marked as the server's.
    Own(String),
    Image(ImageContent),
}

/// The result of a server Frank ships, which is every kernel: see `convert_result`.
async fn to_tool_result(
    server: &str,
    tool: &str,
    raw: &Value,
    max_bytes: usize,
    spill_dir: &std::path::Path,
) -> AgentToolResult {
    convert_result(Speaker::Frank, server, tool, raw, max_bytes, spill_dir).await
}

/// Converts a `tools/call` result, block by block and in order (see `block_to_part`). Text over
/// `max_bytes` is cut in the middle: the result is then one notice block that names an
/// `artifact://` spill handle with the full text, followed by the images. An outside server's
/// text is marked (see `mark`): the cut body alone when truncated, else each run of adjacent
/// text blocks joined into one.
async fn convert_result(
    speaker: Speaker,
    server: &str,
    tool: &str,
    raw: &Value,
    max_bytes: usize,
    spill_dir: &std::path::Path,
) -> AgentToolResult {
    let mut parts = Vec::new();
    for block in raw
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        parts.push(block_to_part(block, spill_dir).await);
    }

    let is_error = raw.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let mut text = joined_text(&parts);
    if is_error && text.is_empty() {
        text = format!("MCP tool {server}/{tool} returned an error");
        parts.push(Part::Own(text.clone()));
    }

    let content = match truncate_middle(&text, max_bytes) {
        Some(truncated) => {
            let total_lines = text.lines().count();
            let tokens = frank_fmt::tokens::count_tokens_exact(&text);
            let saved = match save_output(spill_dir, text.as_bytes()).await {
                Ok(handle) => format!(
                    "[Full output: {} (read it with offset/limit)]",
                    frank_tool_api::spill::artifact_url(&handle)
                ),
                Err(_) => "[Could not save the full output]".to_string(),
            };
            let body = mark(speaker, server, truncated.text);
            let notice = format!(
                "Warning: truncated output (original token count: {tokens})\nTotal output lines: {total_lines}\n\n{body}\n\n{saved}"
            );
            std::iter::once(text_block(notice))
                .chain(parts.into_iter().filter_map(|part| match part {
                    Part::Image(image) => Some(UserContent::Image(image)),
                    Part::Text(_) | Part::Own(_) => None,
                }))
                .collect()
        }
        None => {
            let mut content = Vec::with_capacity(parts.len());
            // The outside server's adjacent text blocks not yet marked.
            let mut run: Option<String> = None;
            for part in parts {
                match part {
                    Part::Text(text) if speaker == Speaker::Outside => match &mut run {
                        Some(run) => {
                            run.push('\n');
                            run.push_str(&text);
                        }
                        None => run = Some(text),
                    },
                    part => {
                        if let Some(run) = run.take() {
                            content.push(text_block(mark(speaker, server, run)));
                        }
                        content.push(match part {
                            Part::Text(text) | Part::Own(text) => text_block(text),
                            Part::Image(image) => UserContent::Image(image),
                        });
                    }
                }
            }
            if let Some(run) = run {
                content.push(text_block(mark(speaker, server, run)));
            }
            content
        }
    };

    AgentToolResult {
        content,
        details: None,
        is_error,
        terminate: false,
    }
}

fn joined_text(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            Part::Text(text) | Part::Own(text) => Some(text.as_str()),
            Part::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

async fn block_to_part(block: &Value, spill_dir: &std::path::Path) -> Part {
    match str_field(block, "type") {
        Some("text") => Part::Text(str_field(block, "text").unwrap_or_default().to_owned()),
        Some("image") => Part::Image(ImageContent {
            data: str_field(block, "data").unwrap_or_default().to_owned(),
            mime_type: str_field(block, "mimeType").unwrap_or_default().to_owned(),
        }),
        Some("audio") => Part::Text(format!(
            "[audio {} omitted]",
            str_field(block, "mimeType").unwrap_or_default()
        )),
        Some("resource_link") => Part::Text(resource_link_text(block)),
        Some("resource") => {
            resource_part(block.get("resource").unwrap_or(&Value::Null), spill_dir).await
        }
        kind => Part::Text(format!(
            "[unsupported MCP content {}]",
            kind.unwrap_or("undefined")
        )),
    }
}

fn resource_link_text(block: &Value) -> String {
    let uri = str_field(block, "uri").unwrap_or_default();
    let label = str_field(block, "title")
        .or_else(|| str_field(block, "name"))
        .unwrap_or_default();
    let mut details = Vec::new();
    if let Some(mime) = str_field(block, "mimeType").filter(|mime| !mime.is_empty()) {
        details.push(mime.to_owned());
    }
    if let Some(size) = block.get("size").and_then(Value::as_u64) {
        details.push(format_size(size as usize));
    }
    let details = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    let description = str_field(block, "description")
        .filter(|text| !text.is_empty())
        .map_or_else(String::new, |text| format!(": {text}"));
    format!("[Resource {uri} \"{label}\"{details}{description}]")
}

async fn resource_part(resource: &Value, spill_dir: &std::path::Path) -> Part {
    let uri = str_field(resource, "uri").unwrap_or_default();
    let mime = str_field(resource, "mimeType");
    if let Some(text) = str_field(resource, "text") {
        return Part::Text(text.to_owned());
    }
    let Some(blob) = str_field(resource, "blob") else {
        return Part::Text(format!(
            "[binary resource {uri} ({}) omitted]",
            mime.unwrap_or("unknown type")
        ));
    };
    if let Some(mime) = mime.filter(|mime| mime.starts_with("image/")) {
        return Part::Image(ImageContent {
            data: blob.to_owned(),
            mime_type: mime.to_owned(),
        });
    }
    let kind_of =
        |size: usize| format!("{}, {}", mime.unwrap_or("unknown type"), format_size(size));
    let cleaned: String = blob
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .collect();
    let data = match base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned) {
        Ok(data) => data,
        Err(_) => {
            return Part::Text(format!(
                "[Binary resource {uri} ({}) could not be saved]",
                kind_of(0)
            ));
        }
    };
    if is_text_mime(mime) {
        return Part::Text(String::from_utf8_lossy(&data).into_owned());
    }
    let kind = kind_of(data.len());
    Part::Text(match save_output(spill_dir, &data).await {
        Ok(handle) => format!(
            "[Binary resource {uri} ({kind}) saved to {}]",
            frank_tool_api::spill::artifact_url(&handle)
        ),
        Err(_) => format!("[Binary resource {uri} ({kind}) could not be saved]"),
    })
}

fn is_text_mime(mime: Option<&str>) -> bool {
    let Some(mime) = mime else { return false };
    let kind = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    kind.starts_with("text/")
        || kind == "application/json"
        || kind.ends_with("+json")
        || kind.ends_with("+xml")
}

fn text_block(text: String) -> UserContent {
    UserContent::Text(TextContent { text })
}

/// Output can carry private data, so only the user may read the file. The exclusive create never
/// follows a link someone else placed at the path. The handle is relative (`frank-result-<hex>`);
/// the absolute path stays in the scratch directory and is not written into the tool result.
async fn save_output(spill_dir: &std::path::Path, data: &[u8]) -> std::io::Result<String> {
    let dir = spill_dir.to_path_buf();
    let bytes = data.to_vec();
    tokio::task::spawn_blocking(move || frank_tool_api::spill::save_bytes(&dir, &bytes))
        .await
        .map_err(std::io::Error::other)?
}

fn js_number(value: Option<&Value>) -> String {
    match value.and_then(Value::as_f64) {
        Some(number) if number.fract() == 0.0 && number.abs() < 1e15 => (number as i64).to_string(),
        Some(number) => number.to_string(),
        None => "undefined".to_owned(),
    }
}

/// Runs one call and forwards its progress to `on_update`. Progress is written to a channel the
/// call owns; the loop drains it while the call runs and once more after it ends.
async fn drive<'a, F, Out>(
    start: impl FnOnce(mpsc::UnboundedSender<Progress>) -> F,
    on_update: ToolUpdate<'a>,
) -> Out
where
    F: Future<Output = Out>,
{
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
    let call = start(progress_tx);
    tokio::pin!(call);
    let mut live = String::new();
    let answer = loop {
        tokio::select! {
            biased;
            Some(progress) = progress_rx.recv() => on_update(progress_update(progress, &mut live)),
            answer = &mut call => break answer,
        }
    };
    while let Ok(progress) = progress_rx.try_recv() {
        on_update(progress_update(progress, &mut live));
    }
    answer
}

/// The partial result for one progress update. A `frank/output` line appends its text to `live`,
/// or replaces `live` when it carries `replace`, and the partial is all of `live`. Any other
/// progress shows its `message`, else `Progress <n>[/<total>]`.
fn progress_update(progress: Progress, live: &mut String) -> AgentToolResult {
    let text = match progress {
        Progress::Output(output) => {
            if output.replace {
                live.clear();
            }
            live.push_str(&output.text);
            live.clone()
        }
        Progress::Mcp(params) => match str_field(&params, "message") {
            Some(message) => message.to_owned(),
            None => {
                let total = match params.get("total").filter(|total| !total.is_null()) {
                    Some(total) => format!("/{}", js_number(Some(total))),
                    None => String::new(),
                };
                format!("Progress {}{total}", js_number(params.get("progress")))
            }
        },
    };
    AgentToolResult {
        content: vec![text_block(text)],
        details: None,
        is_error: false,
        terminate: false,
    }
}

/// The `timeoutSecs` argument of a kernel tool call: the seconds one cell may run. A zero,
/// negative or non-finite value is no override.
fn timeout_override(args: &JsonObject) -> Option<Duration> {
    args.get("timeoutSecs")
        .and_then(Value::as_f64)
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .filter(|timeout| !timeout.is_zero())
}

/// What a kernel's detached cells leave for later calls on it. The registry shares one slot per
/// kernel, so a lazy kernel's cell still delivers once even though each call builds a fresh tool.
pub(crate) type PendingSlot = Arc<Mutex<Pending>>;

#[derive(Default)]
pub struct Pending {
    /// The result the next call delivers. `Err` carries the failure's message, as `execute`
    /// would have returned it.
    result: Option<Result<AgentToolResult, String>>,
    /// The cancel tokens of detached cells, which `reset` fires: their turn may be over, so no
    /// other signal reaches them.
    detached: Vec<CancellationToken>,
    /// The same cells' reset marks, fired before the cancels so a cell knows a reset stopped it.
    reset_marks: Vec<CancellationToken>,
}

/// Puts `first`'s blocks ahead of `second`'s, so a delivered result reads in cell order.
fn prepend_result(first: AgentToolResult, second: AgentToolResult) -> AgentToolResult {
    AgentToolResult {
        content: [first.content, second.content].concat(),
        details: second.details.or(first.details),
        is_error: first.is_error || second.is_error,
        terminate: second.terminate,
    }
}

/// Folds a predecessor's pending result into this cell's own, so the pair is delivered as one
/// result, exactly once, by whichever call ends up returning it.
fn combine_pending(
    prior: Option<Result<AgentToolResult, String>>,
    own: Result<AgentToolResult, String>,
) -> Result<AgentToolResult, String> {
    match (prior, own) {
        (None, own) => own,
        (Some(Ok(prior)), Ok(own)) => Ok(prepend_result(prior, own)),
        (Some(Ok(prior)), Err(message)) => {
            Ok(prepend_result(prior, AgentToolResult::error(message)))
        }
        (Some(Err(message)), Ok(own)) => Ok(prepend_result(AgentToolResult::error(message), own)),
        (Some(Err(message)), Err(error)) => Err(format!("{message}\n\n{error}")),
    }
}

/// How the failure of a server that died begins; frank-mcp's `client.rs` owns the text
/// (`SERVER_EXITED`) and may append the reason and the server's last output.
const SERVER_EXITED_PREFIX: &str = "MCP server exited";

/// One kernel cell in the detached task: the call, its conversion, and the restart escalation
/// for a timeout or an unanswered cancel. Progress goes to the channel the foreground owns;
/// after a detach its receiver is gone and the sends are dropped. A cell the runner could not
/// answer for still returns what it printed, and says when the kernel was lost with it.
#[allow(clippy::too_many_arguments)]
async fn run_cell(
    client: Arc<McpClient>,
    remote: String,
    ext: Arc<str>,
    arguments: Value,
    meta: JsonObject,
    policy: CallPolicy,
    cancel: CancellationToken,
    reset_mark: &CancellationToken,
    progress: mpsc::UnboundedSender<Progress>,
    output_max_bytes: usize,
    spill_dir: PathBuf,
) -> Result<AgentToolResult, String> {
    let call_id = meta
        .get(META_TOOL_CALL_ID)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let (tap, mut tapped) = mpsc::unbounded_channel();
    let mut printed = String::new();
    let mut forward = |update: Progress| {
        if let Progress::Output(output) = &update {
            if output.replace {
                printed.clear();
            }
            printed.push_str(&output.text);
        }
        // A detached cell has no receiver left.
        let _ = progress.send(update);
    };
    let answer = {
        let call = client.call_tool_with(&remote, arguments, meta, policy, tap, &cancel);
        tokio::pin!(call);
        loop {
            tokio::select! {
                biased;
                Some(update) = tapped.recv() => forward(update),
                answer = &mut call => break answer,
            }
        }
    };
    while let Ok(update) = tapped.try_recv() {
        forward(update);
    }
    let stopped_by_reset =
        matches!(answer, Err(CallFailure::Cancelled { .. })) && reset_mark.is_cancelled();
    let raw = match answer {
        // A runner's bare `cell cancelled`, or no answer, carries none of the printed output.
        Err(CallFailure::Cancelled { answered })
            if stopped_by_reset
                && answered
                    .as_ref()
                    .is_none_or(|raw| raw["content"][0]["text"] == "cell cancelled") =>
        {
            if answered.is_none() {
                client.restart_child().await;
            }
            let mut text = printed;
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str("cell cancelled");
            json!({ "content": [{ "type": "text", "text": text }] })
        }
        Ok(raw)
        | Err(CallFailure::Cancelled {
            answered: Some(raw),
        }) => raw,
        Err(failure) => {
            if matches!(
                failure,
                CallFailure::TimedOut(_) | CallFailure::Cancelled { answered: None }
            ) {
                client.restart_child().await;
            }
            if matches!(failure, CallFailure::Cancelled { .. }) {
                return Err(failure.into_message());
            }
            let kernel_lost = !matches!(
                &failure,
                CallFailure::Failed(message) if !message.starts_with(SERVER_EXITED_PREFIX)
            );
            let mut text = printed;
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&failure.into_message());
            if kernel_lost {
                text.push_str("\nthe kernel restarted and its variables are gone");
            }
            // The shape of a runner's own error, so the output gets the same cap and spill.
            json!({ "content": [{ "type": "text", "text": text }], "isError": true })
        }
    };
    let mut result = to_tool_result(&ext, &remote, &raw, output_max_bytes, &spill_dir).await;
    if stopped_by_reset {
        // The reset asked for this stop, so it is no error of the call that delivers it. The
        // label goes on after the output cap, which therefore cannot cut it.
        result.content.insert(
            0,
            text_block(format!(
                "The output below is from the earlier detached eval cell {call_id}, which this reset stopped."
            )),
        );
        result.is_error = false;
    }
    Ok(result)
}

/// Owns the parent-cancel watcher task of one kernel cell: dropping the guard aborts the
/// watcher, so a panic in `run_cell` cannot leak it past the cell task's exit.
struct WatcherGuard {
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// One extension tool, as the agent sees it. The model calls it as `definition.name`; the call
/// goes to the extension as `tools/call` for `remote`. Holds the client weakly, as `McpTool`
/// does. A kernel tool carries `lease`: one call runs at a time, and a model call waits its turn
/// for the kernel.
pub struct ExtAgentTool {
    definition: Tool,
    ext: Arc<str>,
    remote: String,
    client: Weak<McpClient>,
    root_session_id: Arc<str>,
    policy: CallPolicy,
    lease: Option<KernelLease>,
    speaker: Speaker,
    pending: PendingSlot,
    output_max_bytes: usize,
    spill_dir: PathBuf,
}

/// The steer signal `execute` hands over: it never fires, because a caller with no
/// steering channel (a hook) has no message to reach the model.
static NEVER_STEER: LazyLock<CancellationToken> = LazyLock::new(CancellationToken::new);

/// The note beside `NEVER_STEER`, which stays unset.
static NO_NOTE: OnceLock<String> = OnceLock::new();

impl AgentTool for ExtAgentTool {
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
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        self.execute_with(
            call_id,
            args,
            CallSignals {
                cancel,
                steer: &NEVER_STEER,
                steer_note: &NO_NOTE,
            },
            on_update,
        )
    }

    fn execute_with<'a>(
        &'a self,
        call_id: &'a str,
        args: &'a JsonObject,
        signals: CallSignals<'a>,
        on_update: ToolUpdate<'a>,
    ) -> BoxFuture<'a, Result<AgentToolResult>> {
        Box::pin(async move {
            if self.lease.is_some() {
                self.execute_kernel(call_id, args, signals, on_update).await
            } else {
                self.execute_plain(call_id, args, signals.cancel, on_update).await
            }
        })
    }
}

impl ExtAgentTool {
    /// A call with no lease. An outside server's result and failure message are marked.
    async fn execute_plain(
        &self,
        call_id: &str,
        args: &JsonObject,
        cancel: &CancellationToken,
        on_update: ToolUpdate<'_>,
    ) -> Result<AgentToolResult> {
        let Some(client) = self.client.upgrade() else {
            return Ok(AgentToolResult::error(format!(
                "extension {} is closed",
                self.ext
            )));
        };
        let mut meta = JsonObject::new();
        meta.insert(META_SESSION_ID.to_owned(), json!(&*self.root_session_id));
        meta.insert(META_TOOL_CALL_ID.to_owned(), json!(call_id));
        let arguments = Value::Object(args.clone());
        let answer = drive(
            |progress| {
                client.call_tool_with(
                    &self.remote,
                    arguments,
                    meta,
                    self.policy,
                    progress,
                    cancel,
                )
            },
            on_update,
        )
        .await;
        let raw = match answer {
            Ok(raw)
            | Err(CallFailure::Cancelled {
                answered: Some(raw),
            }) => raw,
            Err(failure) => {
                return Err(anyhow!(mark(
                    self.speaker,
                    &self.ext,
                    failure.into_message()
                )));
            }
        };
        Ok(convert_result(
            self.speaker,
            &self.ext,
            &self.remote,
            &raw,
            self.output_max_bytes,
            &self.spill_dir,
        )
        .await)
    }

    /// A kernel cell: it runs in a task that holds the lease, so a steer returns a placeholder
    /// and leaves the cell running, its side effects done once, its result delivered once by
    /// the next call. The lease is held in the task, and cells serialize on it.
    async fn execute_kernel(
        &self,
        call_id: &str,
        args: &JsonObject,
        signals: CallSignals<'_>,
        on_update: ToolUpdate<'_>,
    ) -> Result<AgentToolResult> {
        let Some(client) = self.client.upgrade() else {
            return Ok(AgentToolResult::error(format!(
                "extension {} is closed",
                self.ext
            )));
        };
        let Some(lease) = self.lease.clone() else {
            return Ok(AgentToolResult::error(format!(
                "extension {} is not a kernel",
                self.ext
            )));
        };
        let mut meta = JsonObject::new();
        meta.insert(META_SESSION_ID.to_owned(), json!(&*self.root_session_id));
        meta.insert(META_TOOL_CALL_ID.to_owned(), json!(call_id));
        let policy = match timeout_override(args) {
            Some(timeout) => CallPolicy {
                timeout: Some(timeout + self.policy.wait_after_cancel.unwrap_or_default()),
                wait_after_cancel: self.policy.wait_after_cancel,
            },
            None => self.policy,
        };
        // A reset discards the kernel's state, so it does not wait for a cell nobody is waiting on.
        let reset = args.get("reset").and_then(Value::as_bool) == Some(true);
        if reset {
            let mut slot = lock(&self.pending);
            for mark in slot.reset_marks.drain(..) {
                mark.cancel();
            }
            for cell in slot.detached.drain(..) {
                cell.cancel();
            }
        }
        let arguments = Value::Object(args.clone());
        let child_cancel = CancellationToken::new();
        let reset_mark = CancellationToken::new();
        let parent_cancel = signals.cancel.clone();
        let (result_tx, mut result_rx) = oneshot::channel();
        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<Progress>();
        let mut task = tokio::spawn({
            let client = Arc::clone(&client);
            let remote = self.remote.clone();
            let ext = Arc::clone(&self.ext);
            let pending = Arc::clone(&self.pending);
            let spill_dir = self.spill_dir.clone();
            let output_max_bytes = self.output_max_bytes;
            let cancel = child_cancel.clone();
            let reset_mark = reset_mark.clone();
            let call_id = call_id.to_owned();
            let parent_cancel = parent_cancel.clone();
            let progress = progress_tx.clone();
            let drop_progress = progress_tx;
            async move {
                // Forward a parent cancel to this cell even when the foreground future
                // is gone: the watcher is owned by this task, so a plain foreground drop
                // without a parent cancel leaves the cell running, and a parent cancel
                // still trips `child_cancel`.
                let watcher = WatcherGuard {
                    handle: {
                        let child = cancel.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                () = parent_cancel.cancelled() => child.cancel(),
                                () = child.cancelled() => {}
                            }
                        })
                    },
                };
                // The lease is held here, past the foreground's return, so the cell
                // finishes before any later cell starts and the kernel state is never
                // torn between two cells. Taking the predecessor's pending result under
                // the lease folds two parked results into one delivery.
                let queued = lease.0.lock();
                tokio::pin!(queued);
                let _lease = tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        watcher.handle.abort();
                        if reset_mark.is_cancelled() {
                            // Keeping this cell's place in the lease queue puts the line in
                            // the slot before the reset's own cell reads it.
                            let _lease = queued.await;
                            let line = AgentToolResult {
                                content: vec![text_block(format!(
                                    "The queued eval cell {call_id} was dropped by this reset before it ran."
                                ))],
                                details: None,
                                is_error: false,
                                terminate: false,
                            };
                            let mut slot = lock(&pending);
                            let prior = slot.result.take();
                            slot.result = Some(combine_pending(prior, Ok(line)));
                        }
                        return (None, Err("cancelled".to_owned()));
                    }
                    guard = &mut queued => guard,
                };
                let prior = lock(&pending).result.take();
                // A reset starts a fresh kernel process, so the old helper and its memory are released.
                // The new child connects under no cell cancel. A cancel that arrives during the restart
                // or the ping ends the cell before it is sent. A cell cancelled before this point never
                // ran, so it does not restart the kernel.
                let mut connected: Result<(), String> = Ok(());
                if reset && !cancel.is_cancelled() {
                    client.restart_child().await;
                    connected = client
                        .request_with("ping", json!({}), policy, &CancellationToken::new())
                        .await
                        .map(|_| ())
                        .map_err(CallFailure::into_message);
                }
                let settled = match connected {
                    // The runner may still run a request sent after its cancel notice, so a cancel
                    // that fired during the restart ends the cell here, as the lease path does.
                    Ok(()) if cancel.is_cancelled() => Err("cancelled".to_owned()),
                    Ok(()) => {
                        run_cell(
                            client,
                            remote,
                            ext,
                            arguments,
                            meta,
                            policy,
                            cancel,
                            &reset_mark,
                            progress,
                            output_max_bytes,
                            spill_dir,
                        )
                        .await
                    }
                    Err(message) => Err(message),
                };
                drop(drop_progress);
                watcher.handle.abort();
                let settled = combine_pending(prior.clone(), settled);
                // If the foreground already returned its placeholder, the oneshot has no
                // receiver: park the settled result for the next call instead.
                if result_tx.send(settled.clone()).is_err() {
                    lock(&pending).result = Some(settled.clone());
                }
                (prior, settled)
            }
        });
        // Forward progress only while the foreground waits: `on_update` borrows this
        // call, so after a detach the task's progress sends are dropped instead.
        let mut live = String::new();
        let outcome = loop {
            tokio::select! {
                biased;
                settled = task_foreground(&mut task) => break Ok(Some(settled.1)),
                result = &mut result_rx => break Ok(Some(match result {
                    Ok(result) => result,
                    Err(_) => task_foreground(&mut task).await.1,
                })),
                Some(progress) = progress_rx.recv() => on_update(progress_update(progress, &mut live)),
                () = signals.steer.cancelled() => {
                    let mut slot = lock(&self.pending);
                    slot.reset_marks.push(reset_mark.clone());
                    slot.detached.push(child_cancel.clone());
                    break Ok(None);
                }
                () = signals.cancel.cancelled() => {
                    // An explicit cancel ends the cell once, settled here, and never
                    // delivers its result a second time. The predecessor this call
                    // folded into its settled value was taken from the slot under the
                    // lease; re-park it (only if the slot is still empty) so the next
                    // call delivers it, rather than discarding it by taking the slot.
                    child_cancel.cancel();
                    let (prior, _settled) = task_foreground(&mut task).await;
                    if let Some(prior) = prior {
                        lock(&self.pending).result.get_or_insert(prior);
                    }
                    break Err(anyhow!("cancelled"));
                }
            }
        };
        match outcome {
            Ok(Some(settled)) => match settled {
                Ok(result) => Ok(result),
                Err(message) => Err(anyhow!(message)),
            },
            Ok(None) => detach_result(call_id),
            Err(error) => Err(error),
        }
    }
}

/// Awaits the detached cell's handle, converting a task panic into the error the cell would
/// have carried. The task returns the predecessor it folded (taken from the slot under the
/// lease) beside its settled value; the foreground never takes the slot itself, so it
/// cannot steal a result parked for a later cell.
async fn task_foreground(
    task: &mut tokio::task::JoinHandle<(Option<Result<AgentToolResult, String>>, Result<AgentToolResult, String>)>,
) -> (Option<Result<AgentToolResult, String>>, Result<AgentToolResult, String>) {
    match task.await {
        Ok(result) => result,
        Err(error) => (None, Err(format!("kernel cell task failed: {error}"))),
    }
}

/// The placeholder a steered cell returns: the cell keeps running in its task, and its result
/// arrives with the next call on this kernel. Naming the call id lets the model correlate.
fn detach_result(call_id: &str) -> Result<AgentToolResult> {
    Ok(AgentToolResult {
        content: vec![text_block(format!(
            "eval cell {call_id} is still running; do not re-run it. Its output arrives with your next eval call on this kernel."
        ))],
        details: None,
        is_error: false,
        terminate: false,
    })
}

/// The model-facing definition of tool `name` of extension `ext`, from the `tools/list` entry
/// `def` the extension gave for its own name.
pub fn ext_definition(ext: &str, name: &str, def: &McpToolDef) -> Tool {
    Tool {
        name: name.to_owned(),
        description: description(ext, def),
        parameters: parameters(&def.input_schema),
    }
}

/// The agent tool that calls `remote` on `ext` under `definition.name`, with a shared
/// pending-result slot. A row's text is an outside server's, a bundled piece's is Frank's.
pub fn ext_tool_with_pending(
    ext: &Extension,
    remote: &str,
    definition: Tool,
    root_session_id: Arc<str>,
    output_max_bytes: usize,
    spill_dir: &std::path::Path,
    pending: PendingSlot,
) -> Box<dyn AgentTool> {
    Box::new(ExtAgentTool {
        definition,
        ext: Arc::clone(&ext.name),
        remote: remote.to_owned(),
        client: Arc::downgrade(&ext.client),
        root_session_id,
        policy: ext.call,
        lease: ext.lease.clone(),
        speaker: match ext.origin {
            Origin::Row(_) => Speaker::Outside,
            Origin::Piece => Speaker::Frank,
        },
        pending,
        output_max_bytes,
        spill_dir: spill_dir.to_path_buf(),
    })
}

/// The agent tool that calls `remote` on `ext` under `definition.name`. A keyless slot is
/// fine only for a plain tool (no lease): `execute_kernel` is unreachable for it, so it
/// never detaches and never parks. A kernel remote (lease present) must go through
/// `ext_tool_with_pending` with the registry slot keyed `<ext>\0<remote>`.
pub fn ext_tool(
    ext: &Extension,
    remote: &str,
    definition: Tool,
    root_session_id: Arc<str>,
    output_max_bytes: usize,
    spill_dir: &std::path::Path,
) -> Box<dyn AgentTool> {
    ext_tool_with_pending(
        ext,
        remote,
        definition,
        root_session_id,
        output_max_bytes,
        spill_dir,
        PendingSlot::default(),
    )
}
