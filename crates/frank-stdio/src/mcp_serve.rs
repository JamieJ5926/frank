//! `frank mcp serve`: MCP over stdio, so any MCP harness can drive Frank.
//!
//! The loop is newline-delimited JSON-RPC,
//! dispatching `initialize`, `tools/list`, `tools/call` and `ping`. A notification (no id) gets no
//! reply. Tool schemas come from `Setup::definitions` under the `[tools]` gate. A built-in tool
//! runs in-process through `AgentTool::execute`. The `prompt` tool runs a prompt on a daemon
//! session through the `held` client, the same one `frank -p` uses, and falls back to the
//! in-process prompt when no daemon is reachable. A `bash` call passes the agent gate's deny policy
//! first ([`BashDeny`]); ask rules are not applied.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::io::{self, Write};
use std::pin::{Pin, pin};
use std::rc::Rc;

use anyhow::{Result, bail};
use frank_lanes::children::{LaneSpawn, LaneSpawner};
use frank_rpc::jsonl::write_record;
use frank_runtime::runtime::{SessionFlags, TRANSCRIPT_UNWRITTEN, Unsaved};
use frank_runtime::runtime::bash_deny::BashDeny;
use frank_runtime::runtime::setup::Setup;
use frank_settings::mcp::McpSettings;
use frank_settings::rpc::RpcSettings;
use frank_tool_api::api::{Handles, ToolDefinition, ToolHost};
use frank_tools_lanes::tools::yield_tool::LastAssistantText;
use frank_types::{AgentEvent, AssistantContent, Message, StopReason, TextContent, UserContent};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::reply::{failure_text, refusal_text};
use crate::stdin::spawn_reader;

/// The tool that runs a prompt on a session. Built-in tools keep their own names.
const PROMPT_TOOL: &str = "prompt";

/// The task word: the `lane-start` goal argument's name and the seat a lane runs under when its
/// caller names none, the same default `frank lane spawn` uses. The task tool's name is the same
/// word, so its constant carries it without another seat-name literal in this crate.
const TASK_SEAT: &str = frank_tools_lanes::tools::task::NAME.as_str();

/// The future `PromptDaemon::connect` returns.
type ConnectFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<Box<dyn HeldPrompt>>>> + 'a>>;

/// The daemon side of the `prompt` tool (old `held::connect` and `run::lane_spawner`).
pub trait PromptDaemon {
    /// Old `held::connect(None, None, trust_override, flags)`: `None` when the run opens the session itself.
    /// Gives up with an error when `cancel` fires.
    fn connect<'a>(
        &'a self,
        trust_override: Option<bool>,
        flags: &'a SessionFlags<'a>,
        cancel: &'a CancellationToken,
    ) -> ConnectFuture<'a>;
    /// Old `run::lane_spawner(trust_override)`.
    fn lane_spawner(&self, trust_override: Option<bool>) -> Result<Rc<dyn LaneSpawner>, String>;
}
/// A session the daemon holds (old `held::Held`, its `prompt` only).
pub trait HeldPrompt {
    fn prompt<'a>(
        &'a self,
        text: &'a str,
        cancel: &'a CancellationToken,
        on_event: &'a mut dyn FnMut(AgentEvent),
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + 'a>>;
    /// True once the connection to the daemon has closed, so a prompt on it is never sent.
    fn is_closed(&self) -> bool;
    /// Reopens the same session on the daemon that answers now, or `None` when none answers.
    fn reconnect<'a>(
        &'a self,
        trust_override: Option<bool>,
        flags: &'a SessionFlags<'a>,
    ) -> ConnectFuture<'a>;
}

struct Serve<'d> {
    setup: Setup,
    trust: Option<bool>,
    definitions: Vec<ToolDefinition>,
    bash_deny: BashDeny,
    /// The session the `prompt` tool drives. The `held` client redials itself only during a turn, so
    /// `prompt` reconnects one whose connection closed between turns.
    session: Option<Box<dyn HeldPrompt>>,
    daemon: &'d dyn PromptDaemon,
}

/// Serves MCP over stdio until stdin closes.
pub async fn run(
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    daemon: &dyn PromptDaemon,
) -> Result<()> {
    // The `task` tool starts child lanes with `spawn_local`, which needs a LocalSet. This server
    // does not offer `task`, but the same LocalSet keeps a later caller from needing a second path.
    tokio::task::LocalSet::new()
        .run_until(Box::pin(async {
            let setup = Setup::load(trust_override)?;
            let mut names = frank_runtime::runtime::setup::resolve_tool_names(
                &setup.loaded.settings.default_tools,
            )?;
            // No subagents registry is built here, so `task` cannot be offered.
            names.retain(|name| *name != frank_tools_lanes::tools::task::NAME);
            let (filter, read_scope) =
                frank_runtime::runtime::setup::tool_gate(&setup, flags.overrides)?;
            // The file tools refuse the live databases here as they do in a chat.
            let mut handles = Handles::default();
            frank_archive::index::mount_refusal(
                &mut handles,
                vec![
                    frank_archive::index::LiveDatabase::Index(setup.index_location()),
                    frank_archive::index::LiveDatabase::Archive(setup.sessions_archive_location()),
                ],
            );
            let host = ToolHost {
                filter,
                read_scope,
                handles,
                ..ToolHost::default()
            };
            let auth_dir =
                frank_archive::accounts::auth_dir(setup.global_only.settings.auth_dir.as_deref());
            let loaded = frank_archive::accounts::load(&setup.agent_dir, auth_dir)?;
            frank_runtime::runtime::setup::print_warnings(&loaded.warnings);
            let (definitions, _jobs) = setup.definitions(
                &names,
                &host,
                None,
                0,
                None,
                None,
                &LastAssistantText::new(),
                None,
                Vec::new(),
                &[],
                "mcp-serve",
                None,
                Default::default(),
                None,
                None,
                frank_runtime::runtime::setup::load_rules(
                    &setup.agent_dir,
                    setup.project_config().as_deref(),
                    &mut Vec::new(),
                )
                .into(),
            )?;
            let rpc = setup.loaded.settings.get::<RpcSettings>().clone();
            let line_max = setup
                .loaded
                .settings
                .get::<McpSettings>()
                .stdio_line_max_bytes;
            let bash_deny = BashDeny::load(&setup, &definitions)?;
            let mut serve = Serve {
                trust: trust_override,
                setup,
                definitions,
                bash_deny,
                session: None,
                daemon,
            };
            let (tx, mut lines) = mpsc::channel(rpc.stdin_queue_depth.max(1));
            spawn_reader(tx, line_max, "mcp.stdioLineMaxBytes");
            // What arrived during a tool call, handled after it in arrival order.
            let mut queue = VecDeque::new();
            loop {
                let item = match queue.pop_front() {
                    Some(item) => item,
                    None => match lines.recv().await {
                        Some(line) => match incoming(line) {
                            Some(item) => item,
                            None => continue,
                        },
                        None => break,
                    },
                };
                let (id, message) = match item {
                    Incoming::Request(id, message) => (id, message),
                    // No call is running and nothing is queued, so there is nothing to stop.
                    Incoming::Cancelled(_) => continue,
                    Incoming::Unparsed(parse_error) => {
                        error(Value::Null, -32700, &parse_error)?;
                        continue;
                    }
                    Incoming::Failed(read_error) => return Err(read_error.into()),
                };
                match message["method"].as_str().unwrap_or("") {
                    "initialize" => result(id, serve.initialize(&message["params"])?)?,
                    "tools/list" => result(id, json!({"tools": serve.tools()}))?,
                    "tools/call" => {
                        let cancel = CancellationToken::new();
                        let call = serve.call(&message["params"], flags, &cancel);
                        let outcome = read_during(call, &id, &cancel, &mut lines, &mut queue).await;
                        // A cancelled request gets no response.
                        if !cancel.is_cancelled() {
                            match outcome {
                                Ok(value) => result(id, value)?,
                                Err(err) => error(id, -32602, &format!("{err:#}"))?,
                            }
                        }
                    }
                    "ping" => result(id, json!({}))?,
                    _ => error(id, -32601, "Method not found")?,
                }
            }
            Ok(())
        }))
        .await
}

/// One input item the loop acts on.
enum Incoming {
    /// A message with an id, and that id.
    Request(Value, Value),
    /// `notifications/cancelled`, holding its `requestId`.
    Cancelled(Value),
    Unparsed(String),
    Failed(io::Error),
}

/// Classifies a line. `None` for any other notification: it carries no id and gets no reply.
fn incoming(line: io::Result<String>) -> Option<Incoming> {
    let line = match line {
        Ok(line) => line,
        Err(read_error) => return Some(Incoming::Failed(read_error)),
    };
    let mut message: Value = match serde_json::from_str(&line) {
        Ok(message) => message,
        Err(parse_error) => return Some(Incoming::Unparsed(parse_error.to_string())),
    };
    match message.get("id").filter(|id| !id.is_null()) {
        Some(id) => Some(Incoming::Request(id.clone(), message)),
        None if message["method"] == "notifications/cancelled" => {
            Some(Incoming::Cancelled(message["params"]["requestId"].take()))
        }
        None => None,
    }
}

/// Awaits the running tool call `id` while still reading input. A cancellation of `id` cancels its
/// token, one of a queued request drops it, and everything else is queued. The call is always
/// awaited to its end, so a daemon turn is cancelled and followed. Closed input cancels nothing.
async fn read_during<T>(
    call: impl Future<Output = T>,
    id: &Value,
    cancel: &CancellationToken,
    lines: &mut mpsc::Receiver<io::Result<String>>,
    queue: &mut VecDeque<Incoming>,
) -> T {
    let mut call = pin!(call);
    let mut open = true;
    loop {
        tokio::select! {
            biased;
            line = lines.recv(), if open => match line {
                Some(line) => match incoming(line) {
                    Some(Incoming::Cancelled(target)) if target == *id => cancel.cancel(),
                    Some(Incoming::Cancelled(target)) => queue.retain(|item| {
                        !matches!(item, Incoming::Request(queued, _) if *queued == target)
                    }),
                    Some(item) => queue.push_back(item),
                    None => {}
                },
                None => open = false,
            },
            outcome = &mut call => return outcome,
        }
    }
}

impl Serve<'_> {
    /// The initialize result: the client's requested version when Frank offers it, else the
    /// newest configured one.
    fn initialize(&self, params: &Value) -> Result<Value> {
        let requested = params.get("protocolVersion").and_then(Value::as_str);
        let offered = &self.setup.app.mcp.protocol_versions;
        let version = match requested {
            Some(version) if offered.iter().any(|offered| offered == version) => version,
            _ => offered
                .first()
                .map(String::as_str)
                .ok_or_else(|| anyhow::anyhow!("no MCP protocol versions are configured"))?,
        };
        Ok(json!({
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": {
                "name": self.setup.app.mcp.client_name,
                "version": frank_rpc::daemon::build_id().version,
            },
        }))
    }

    /// Every offered built-in tool as an MCP tool, plus the `prompt` tool and the lane tools.
    fn tools(&self) -> Vec<Value> {
        // A lazy tool is mounted with offered() false so a model request omits its schema.
        // This server has no model request: a direct call still runs the tool, so the list
        // includes it. Filtering on offered() would hide webfetch, lsp and the rest of tools.lazy.
        let mut tools: Vec<Value> = self
            .definitions
            .iter()
            .map(|definition| {
                let tool = definition.tool.definition();
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": tool.parameters,
                })
            })
            .collect();
        tools.push(json!({
            "name": PROMPT_TOOL,
            "description": "Run a prompt on a Frank session and return Frank's final reply.",
            "inputSchema": {
                "type": "object",
                "properties": {"prompt": {"type": "string", "description": "The prompt text."}},
                "required": ["prompt"],
            },
        }));
        tools.push(json!({
            "name": "lane-start",
            "description": "Start a Frank lane on the daemon with a task and return its lane id at once.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    (TASK_SEAT): {"type": "string", "description": "The goal the lane works on."},
                    "role": {"type": "string", "description": "The seat the lane runs under. Optional."},
                },
                "required": [TASK_SEAT],
            },
        }));
        tools.push(json!({
            "name": "lane-wait",
            "description": "Wait until a lane reaches a terminal state and return its state and error.",
            "inputSchema": {
                "type": "object",
                "properties": {"lane": {"type": "string", "description": "The lane id."}},
                "required": ["lane"],
            },
        }));
        tools.push(json!({
            "name": "lane-report",
            "description": "Wait until a lane settles and return the text of its report.",
            "inputSchema": {
                "type": "object",
                "properties": {"lane": {"type": "string", "description": "The lane id."}},
                "required": ["lane"],
            },
        }));
        tools
    }

    /// Runs one tool call. `prompt` runs on a daemon session; a built-in tool runs in-process.
    /// A tool failure is an `isError` result, not a JSON-RPC error.
    async fn call(
        &mut self,
        params: &Value,
        flags: &SessionFlags<'_>,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("name is required"))?;
        let arguments = match params.get("arguments") {
            Some(arguments) if arguments.is_object() => arguments.clone(),
            _ => json!({}),
        };
        let outcome = if name == PROMPT_TOOL {
            let text = arguments
                .get("prompt")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("arguments.prompt is required"))?
                .to_owned();
            self.prompt(&text, flags, cancel).await
        } else if matches!(name, "lane-start" | "lane-wait" | "lane-report") {
            self.lane_tool(name, &arguments, cancel).await
        } else {
            self.call_tool(name, &arguments, cancel).await
        };
        let block = |text| UserContent::Text(TextContent { text });
        let (content, is_error) = match outcome {
            Ok(text) => (vec![block(text)], false),
            Err(err) => {
                let kept = err.downcast_ref::<Kept>().map(|kept| kept.answer.clone());
                let content = kept.into_iter().chain([format!("{err:#}")]).map(block).collect();
                (content, true)
            }
        };
        Ok(json!({"content": content, "isError": is_error}))
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: &Value,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let definition = self
            .definitions
            .iter()
            .find(|definition| definition.tool.definition().name == name)
            .ok_or_else(|| anyhow::anyhow!("unknown tool {name}"))?;
        let arguments = arguments.as_object().cloned().unwrap_or_default();
        // The same rewrite the agent loop applies before execute (`prepare_arguments`), so a
        // `todo` call with no `op` still infers one. Schema validation stays in the loop.
        let mut arguments = definition.tool.prepare_arguments(arguments);
        self.bash_deny.check(name, &mut arguments)?;
        let result = definition
            .tool
            .execute("mcp-serve", &arguments, cancel, &|_| {})
            .await?;
        let mut text = String::new();
        for block in &result.content {
            if let UserContent::Text(text_block) = block {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&text_block.text);
            }
        }
        if result.is_error {
            bail!("{text}")
        }
        Ok(text)
    }

    /// Runs a prompt on a session and returns the final assistant reply's text.
    async fn prompt(
        &mut self,
        text: &str,
        flags: &SessionFlags<'_>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let held = match self.session.take() {
            Some(held) if held.is_closed() => {
                let reopened = cancel
                    .run_until_cancelled(held.reconnect(self.trust, flags))
                    .await;
                let Some(reopened) = reopened else {
                    self.session = Some(held);
                    bail!("the prompt was cancelled");
                };
                match reopened? {
                    Some(reopened) => reopened,
                    None => {
                        // Kept, so a later prompt reopens this session once a daemon answers.
                        self.session = Some(held);
                        return self.local_prompt(text, flags, cancel).await;
                    }
                }
            }
            Some(held) => held,
            None => match self.daemon.connect(self.trust, flags, cancel).await? {
                Some(held) => held,
                None => return self.local_prompt(text, flags, cancel).await,
            },
        };
        if cancel.is_cancelled() {
            self.session = Some(held);
            bail!("the prompt was cancelled");
        }
        let mut reply: Option<Message> = None;
        let mut produced = Vec::new();
        let outcome = held
            .prompt(text, cancel, &mut |event: AgentEvent| match event {
                AgentEvent::MessageEnd { message } => reply = Some(message),
                AgentEvent::AgentEnd { messages } => produced = messages,
                _ => {}
            })
            .await;
        match outcome {
            Ok(error) => {
                self.session = Some(held);
                if let Some(error) = error {
                    // The daemon sends no `message_end` for a line it could not write; the run's end still holds it.
                    if error.starts_with(TRANSCRIPT_UNWRITTEN) {
                        return Err(keeping(produced.pop(), anyhow::anyhow!(error)));
                    }
                    bail!("{error}");
                }
                reply_text(reply)
            }
            Err(error) => {
                // A cancel during a reattach is not the end of the session.
                if cancel.is_cancelled() {
                    self.session = Some(held);
                }
                Err(error)
            }
        }
    }

    /// The in-process fallback when no daemon is reachable, the same path print mode takes.
    async fn local_prompt(
        &self,
        text: &str,
        flags: &SessionFlags<'_>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let spawner = self.daemon.lane_spawner(self.trust).map_err(anyhow::Error::msg)?;
        let messages = [text.to_owned()];
        let ran = frank_runtime::runtime::prompt(
            None,
            None,
            self.trust,
            flags,
            &messages,
            Vec::new(),
            cancel,
            &mut |_| {},
            &mut |_| {},
            Some(spawner),
        )
        .await;
        let (produced, failed) = match ran {
            Ok(ran) => ran,
            Err(error) => {
                let answer = error
                    .downcast_ref::<Unsaved>()
                    .and_then(|lost| lost.answered.last().cloned());
                return Err(keeping(answer, error));
            }
        };
        if let Some(failed) = failed {
            eprintln!("frank: warning: {failed}");
        }
        reply_text(produced.last().cloned())
    }

    /// Runs one lane tool through the daemon's lane spawner. `lane-start` returns the new lane's
    /// id; `lane-wait` returns the lane's settled state and error; `lane-report` returns its report.
    async fn lane_tool(
        &self,
        name: &str,
        arguments: &Value,
        cancel: &CancellationToken,
    ) -> Result<String> {
        let spawner = self.daemon.lane_spawner(self.trust).map_err(anyhow::Error::msg)?;
        if name == "lane-start" {
            let task = arguments
                .get(TASK_SEAT)
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("arguments.task is required"))?;
            let role = arguments
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or(TASK_SEAT)
                .to_owned();
            let write_mark = spawner.write_mark();
            let spawned = spawner
                .spawn(LaneSpawn {
                    task: task.to_owned(),
                    verbatim: false,
                    delegation: None,
                    gate_handoff: false,
                    result_check: false,
                    approval_target: None,
                    role: Some(role),
                    parent: None,
                    label: "mcp-serve".to_owned(),
                    queued_at_ms: None,
                    model: None,
                    model_grants: BTreeMap::new(),
                    role_routes: BTreeMap::new(),
                    chain: Vec::new(),
                    thinking: None,
                    approval_mode: None,
                    priority: None,
                    write: false,
                    isolated: false,
                    shared: false,
                    cwd: Some(std::env::current_dir()?),
                    hub_cwd: None,
                    agent: None,
                    concurrency: None,
                    transcripts: None,
                    resume: None,
                    board: None,
                    profile: None,
                    machine: None,
                    context: None,
                    delegable: None,
                    width: None,
                    width_cap: None,
                    reviewers: None,
                    tools: None,
                    budget: Default::default(),
                    review_head: None,
                    revive: None,
                    report_to: None,
                    trust: None,
                })
                .map_err(|err| anyhow::anyhow!("{}", err.message()))?;
            spawner.persisted(write_mark, std::slice::from_ref(&spawned.lane)).await.map_err(anyhow::Error::msg)?;
            return Ok(spawned.lane);
        }
        let lane = arguments
            .get("lane")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("arguments.lane is required"))?;
        // Dropping the wait does not stop the lane.
        let Some(report) = cancel.run_until_cancelled(spawner.follow(lane)).await else {
            bail!("the wait was cancelled")
        };
        let report = report.map_err(anyhow::Error::msg)?;
        if name == "lane-wait" {
            return Ok(json!({
                "lane": report.lane,
                "state": report.state,
                "error": report.error,
            })
            .to_string());
        }
        match report.output {
            Some(text) => Ok(text),
            None => bail!("lane {} has no report", report.lane),
        }
    }
}

/// A failed tool call that had already answered: the result carries the answer before the error.
#[derive(Debug)]
struct Kept {
    answer: String,
    failure: String,
}

impl std::fmt::Display for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.failure)
    }
}

impl std::error::Error for Kept {}

/// `failure`, keeping the text of `reply` when it is a finished answer.
fn keeping(reply: Option<Message>, failure: anyhow::Error) -> anyhow::Error {
    match reply_text(reply) {
        Ok(answer) => Kept { answer, failure: format!("{failure:#}") }.into(),
        Err(_) => failure,
    }
}

/// The final reply's text from the last message: an error reply fails, a refusal carries its
/// refusal line, the rest is the reply's text blocks.
fn reply_text(reply: Option<Message>) -> Result<String> {
    let Some(Message::Assistant(done)) = reply else {
        bail!("the model produced no reply")
    };
    if let Some(text) = failure_text(&done) {
        bail!("{text}");
    }
    let mut text = String::new();
    if done.stop_reason == StopReason::Refusal {
        text.push_str(&refusal_text(&done));
    }
    for block in &done.content {
        if let AssistantContent::Text(part) = block {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&part.text);
        }
    }
    Ok(text)
}

fn result(id: Value, value: Value) -> io::Result<()> {
    write_record(
        &mut io::stdout(),
        &json!({"jsonrpc": "2.0", "id": id, "result": value}),
    )?;
    io::stdout().flush()
}

fn error(id: Value, code: i64, message: &str) -> io::Result<()> {
    write_record(
        &mut io::stdout(),
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )?;
    io::stdout().flush()
}
