//! The Rust extension SDK: the `Extension` trait, the `Manifest` an extension declares, the `Host`
//! handle it calls back into Frank with, and `serve`, which drives all of it over stdio.

pub use frank_ext_wire::ext::{
    CommandReply, CommandSpec, EventName, ExtTab, ResourceRoots, ToolResult,
};
pub use frank_types::hook::{
    HookEvent, HookInput, HookOutput, PostToolUseInput, PreToolUseInput, ResultEdit,
    SessionStartInput, SessionStartReason, StopInput, UserPromptSubmitInput,
};
pub use frank_types::{
    AgentEvent, ImageContent, JsonObject, TextContent, Tool, ToolCall, UserContent,
};

use std::collections::HashMap;
use std::fmt;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use frank_ext_wire::ext::CAPABILITY;
use frank_ext_wire::ext::COMMAND;
use frank_ext_wire::ext::CommandRequest;
use frank_ext_wire::ext::EVENT;
use frank_ext_wire::ext::EventNotice;
use frank_ext_wire::ext::ExtCaps;
use frank_ext_wire::ext::ExtEvent;
use frank_ext_wire::ext::HOOK;
use frank_ext_wire::ext::HostToolCall;
use frank_ext_wire::ext::META_SESSION_ID;
use frank_ext_wire::ext::META_TOOL_CALL_ID;
use frank_ext_wire::ext::OUTPUT;
use frank_ext_wire::ext::PROTOCOL;
use frank_ext_wire::ext::TOOLS_CALL;
use frank_ext_wire::ext::ToolOutput;
use frank_ext_wire::rpc::HOOK_NOT_DECLARED;
use frank_ext_wire::rpc::INTERNAL_ERROR;
use frank_ext_wire::rpc::INVALID_PARAMS;
use frank_ext_wire::rpc::INVALID_REQUEST;
use frank_ext_wire::rpc::METHOD_NOT_FOUND;
use frank_ext_wire::rpc::Message;
use frank_ext_wire::rpc::PARSE_ERROR;
use frank_ext_wire::rpc::RpcError;
use frank_ext_wire::rpc::UNKNOWN_COMMAND;
use frank_types::hook::HookRequest;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio::task::JoinError;

/// What `Host::call_tool` returns when the host answered with an RPC error, when the pipe closed
/// before it answered, or when its answer did not parse as a tool result.
#[derive(Debug, Clone)]
pub struct HostError {
    pub code: i64,
    pub message: String,
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for HostError {}

#[derive(Debug, Clone, Copy)]
pub enum LogLevel {
    Debug,
    Info,
    Warning,
    Error,
}

impl LogLevel {
    fn wire(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// The handle an extension calls back into Frank with. Each incoming request gets its own.
#[derive(Clone)]
pub struct Host {
    session_id: Arc<str>,
    call_id: Option<u64>,
    tool_call_id: Option<String>,
    link: Link,
}

impl Host {
    fn for_session(link: &Link, session_id: String) -> Self {
        Self {
            session_id: Arc::from(session_id),
            call_id: None,
            tool_call_id: None,
            link: link.clone(),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: JsonObject,
    ) -> Result<ToolResult, HostError> {
        let id = format!("e{}", self.link.next_id.fetch_add(1, Ordering::Relaxed));
        let params = HostToolCall {
            session_id: self.session_id.to_string(),
            name: name.to_owned(),
            arguments,
            parent_tool_call_id: self.tool_call_id.clone(),
        };
        let (answer, waiter) = oneshot::channel();
        {
            let mut pending = self
                .link
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(table) = pending.as_mut() else {
                return Err(pipe_closed());
            };
            table.insert(id.clone(), answer);
        }
        let mut call = NestedCall::new(&self.link, &id);
        let params = serde_json::to_value(params).expect("a host tool call serializes");
        let request = Message::request_with(Value::String(id.clone()), TOOLS_CALL, Some(params));
        if !self.link.send(&request) {
            call.disarm();
            if let Some(table) = self
                .link
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
            {
                table.remove(&id);
            }
            return Err(pipe_closed());
        }
        let value = match waiter.await {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                call.disarm();
                return Err(HostError {
                    code: error.code,
                    message: error.message,
                });
            }
            Err(_) => {
                call.disarm();
                return Err(pipe_closed());
            }
        };
        call.disarm();
        serde_json::from_value(value).map_err(|error| HostError {
            code: INTERNAL_ERROR,
            message: error.to_string(),
        })
    }

    pub fn output(&self, text: &str) {
        let Some(call_id) = self.call_id else {
            return;
        };
        let params = ToolOutput {
            call_id,
            text: text.to_owned(),
            replace: false,
        };
        let params = serde_json::to_value(params).expect("tool output serializes");
        self.link.send(&Message::notification(OUTPUT, Some(params)));
    }

    pub fn log(&self, level: LogLevel, message: &str) {
        self.link.log(level.wire(), message);
    }
}

fn pipe_closed() -> HostError {
    HostError {
        code: INTERNAL_ERROR,
        message: "the host closed the pipe before it answered".to_owned(),
    }
}

/// A tool result holding one text block that succeeded.
pub fn text_result(text: impl Into<String>) -> ToolResult {
    ToolResult {
        content: vec![UserContent::Text(TextContent { text: text.into() })],
        is_error: false,
    }
}

/// A tool result holding one text block that reports a failure.
pub fn error_result(text: impl Into<String>) -> ToolResult {
    ToolResult {
        content: vec![UserContent::Text(TextContent { text: text.into() })],
        is_error: true,
    }
}

/// One `frank/tools/call` in flight. Dropping it before it is disarmed means the call was
/// abandoned, by a cancelled handler, a panic or a caller dropping the future, so the host is
/// told to cancel the nested call it is running.
struct NestedCall {
    link: Link,
    id: String,
    armed: bool,
}

impl NestedCall {
    fn new(link: &Link, id: &str) -> Self {
        Self {
            link: link.clone(),
            id: id.to_owned(),
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for NestedCall {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let waiting = self
            .link
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|table| table.remove(&self.id))
            .is_some();
        if waiting {
            let params = json!({ "requestId": self.id, "reason": "Cancelled" });
            self.link.send(&Message::notification(
                "notifications/cancelled",
                Some(params),
            ));
        }
    }
}

/// What an extension declares to Frank: its tools, the hooks and events it takes, its slash
/// commands, its panel tabs and its resource roots.
#[derive(Debug, Clone)]
pub struct Manifest {
    pub name: String,
    pub tools: Vec<Tool>,
    pub hooks: Vec<HookEvent>,
    pub events: Vec<EventName>,
    pub commands: Vec<CommandSpec>,
    pub tabs: Vec<ExtTab>,
    pub roots: ResourceRoots,
}

impl Manifest {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            tools: Vec::new(),
            hooks: Vec::new(),
            events: Vec::new(),
            commands: Vec::new(),
            tabs: Vec::new(),
            roots: ResourceRoots::default(),
        }
    }

    pub fn tool(mut self, tool: Tool) -> Self {
        self.tools.push(tool);
        self
    }

    pub fn hooks(mut self, hooks: &[HookEvent]) -> Self {
        self.hooks.extend_from_slice(hooks);
        self
    }

    pub fn events(mut self, events: &[EventName]) -> Self {
        self.events.extend_from_slice(events);
        self
    }

    pub fn command(mut self, name: impl Into<String>, description: impl Into<String>) -> Self {
        self.commands.push(CommandSpec {
            name: name.into(),
            description: description.into(),
        });
        self
    }

    /// Declares one panel tab. The id is the extension's own; the host adds the `ext.<name>.`
    /// prefix, so the extension never writes it.
    pub fn tab(
        mut self,
        id: impl Into<String>,
        title: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        self.tabs.push(ExtTab {
            id: id.into(),
            title: title.into(),
            body: body.into(),
        });
        self
    }

    /// Declares the directories the host loads resources from: its own skills, prompt templates
    /// and agent files, as absolute paths.
    pub fn roots(mut self, roots: ResourceRoots) -> Self {
        self.roots = roots;
        self
    }
}

/// The contract an extension implements. `manifest` is asked once, before the first call;
/// `call_tool` runs one tool call; `hook` answers one hook event; `command` answers one slash
/// command; `event` sees one agent event.
pub trait Extension: Send + Sync + 'static {
    /// Returns what the extension declares to Frank. Asked once, before the first call.
    fn manifest(&self) -> Manifest;

    fn call_tool(&self, call: ToolCall, _host: Host) -> impl Future<Output = ToolResult> + Send {
        let text = format!("unknown tool {}", call.name);
        async move { error_result(text) }
    }

    fn hook(&self, _input: HookInput, _host: Host) -> impl Future<Output = HookOutput> + Send {
        async { HookOutput::pass() }
    }

    fn command(
        &self,
        name: &str,
        _args: &str,
        _host: Host,
    ) -> impl Future<Output = CommandReply> + Send {
        let text = format!("/{name} has no handler");
        async move { CommandReply::Text { text } }
    }

    fn event(&self, _event: AgentEvent, _host: Host) -> impl Future<Output = ()> + Send {
        async {}
    }
}

/// Runs `ext` as an extension over stdio until stdin closes, then exits 0. Stdin closing is the
/// shutdown signal: the answers already queued are written, and a request still running at that
/// point is dropped rather than holding the process open.
pub fn serve<E: Extension>(ext: E) -> ExitCode {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime builds");
    let code = runtime.block_on(run(ext));
    // Dropping a runtime waits for blocking-pool jobs, which would undo the shutdown rule above
    // for a handler inside `spawn_blocking`.
    runtime.shutdown_background();
    code
}

struct Served<E> {
    manifest: Manifest,
    ext: E,
}

/// One item on the writer's queue. `Line` is a message for the host; `Stop` ends the writer once
/// the lines ahead of it are written, so the process exits without waiting on any handler.
enum Out {
    Line(String),
    Stop,
}

/// The `frank/tools/call` answers waiting on the host, keyed by the extension's request id. `None`
/// once stdin has closed: no host answer can arrive, so no new call may wait.
type Pending = Arc<Mutex<Option<HashMap<String, oneshot::Sender<Result<Value, RpcError>>>>>>;

/// The shared state every request and notification reaches through. Clones share the tables.
#[derive(Clone)]
struct Link {
    out: UnboundedSender<Out>,
    pending: Pending,
    running: Arc<Mutex<HashMap<String, AbortHandle>>>,
    next_id: Arc<AtomicU64>,
}

impl Link {
    fn send(&self, message: &Message) -> bool {
        message.line().map(|line| self.out.send(Out::Line(line)).is_ok()).unwrap_or(false)
    }

    fn log(&self, level: &str, message: &str) {
        self.send(&Message::notification(
            "notifications/message",
            Some(json!({ "level": level, "data": message })),
        ));
    }

    fn resolve(&self, id: Option<Value>, result: Option<Value>, error: Option<RpcError>) {
        let Some(Value::String(key)) = id else {
            return;
        };
        let waiter = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|table| table.remove(&key));
        let Some(waiter) = waiter else {
            return;
        };
        let answer = match error {
            Some(error) => Err(error),
            None => Ok(result.unwrap_or(Value::Null)),
        };
        let _ = waiter.send(answer);
    }

    fn cancel(&self, id: &Value) {
        let handler = self
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id.to_string());
        if let Some(handler) = handler {
            handler.abort();
        }
    }

    /// Closes stdin's consequences: every outstanding `frank/tools/call` fails, and every later
    /// one fails at once instead of waiting for an answer that cannot come.
    fn close(&self) {
        let waiters = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(waiters) = waiters else {
            return;
        };
        for waiter in waiters.into_values() {
            let _ = waiter.send(Err(RpcError {
                code: INTERNAL_ERROR,
                message: pipe_closed().message,
            }));
        }
    }
}

async fn run<E: Extension>(ext: E) -> ExitCode {
    let served = Arc::new(Served {
        manifest: ext.manifest(),
        ext,
    });
    let (out, queue) = tokio::sync::mpsc::unbounded_channel();
    let writer = tokio::spawn(write_lines(queue));
    let link = Link {
        out,
        pending: Arc::new(Mutex::new(Some(HashMap::new()))),
        running: Arc::default(),
        next_id: Arc::new(AtomicU64::new(1)),
    };
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                handle_line(&served, &link, &line);
                // A line buffered behind this one must not starve the request just spawned: the
                // reader yields here so the task starts, and its answer can queue, before the
                // next line is read.
                tokio::task::yield_now().await;
            }
            Ok(None) => {
                // Stdin closed is this process's shutdown: fail the calls that can never be
                // answered, then end the writer after the lines already queued, so the exit
                // depends on no handler finishing.
                link.close();
                let _ = link.out.send(Out::Stop);
                let _ = writer.await;
                return ExitCode::SUCCESS;
            }
            Err(error) => {
                eprintln!("frank-ext: reading stdin: {error}");
                return ExitCode::FAILURE;
            }
        }
    }
}

/// The one writer: every message goes through this queue, so line order is queue order.
async fn write_lines(mut queue: UnboundedReceiver<Out>) {
    let mut stdout = tokio::io::stdout();
    while let Some(item) = queue.recv().await {
        let Out::Line(line) = item else {
            return;
        };
        if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
            return;
        }
    }
}

fn handle_line<E: Extension>(served: &Arc<Served<E>>, link: &Link, line: &str) {
    let raw: Value = match serde_json::from_str(line) {
        Ok(raw) => raw,
        Err(error) => {
            link.send(&Message::error(Value::Null, PARSE_ERROR, error.to_string()));
            return;
        }
    };
    let message: Message = match serde_json::from_value(raw.clone()) {
        Ok(message) if raw.is_object() => message,
        Ok(_) => {
            link.send(&Message::error(
                Value::Null,
                INVALID_REQUEST,
                "not a JSON-RPC request".to_string(),
            ));
            return;
        }
        Err(error) => {
            link.send(&Message::error(
                Value::Null,
                INVALID_REQUEST,
                error.to_string(),
            ));
            return;
        }
    };
    let Message {
        id,
        method,
        params,
        result,
        error,
        ..
    } = message;
    let Some(method) = method else {
        // A `"result": null` answer reads as no result at all, so the raw object decides
        // whether this line answers one of our requests.
        if raw.get("result").is_none() && raw.get("error").is_none() {
            link.send(&Message::error(
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
                "not a JSON-RPC request".to_string(),
            ));
            return;
        }
        link.resolve(id, result, error);
        return;
    };
    let params = params.unwrap_or(Value::Null);
    match id {
        Some(id) => request(served, link, id, &method, params),
        None => notification(served, link, &method, params),
    }
}

fn request<E: Extension>(
    served: &Arc<Served<E>>,
    link: &Link,
    id: Value,
    method: &str,
    params: Value,
) {
    let served = Arc::clone(served);
    match method {
        "initialize" => spawn_request(
            link,
            id,
            async move { initialize(&served.manifest, &params) },
        ),
        "tools/list" => spawn_request(link, id, async move { Ok(tools_list(&served.manifest)) }),
        "tools/call" => spawn_request(link, id, tools_call(served, link.clone(), params)),
        HOOK => spawn_request(link, id, hook_request(served, link.clone(), params)),
        COMMAND => spawn_request(link, id, command_request(served, link.clone(), params)),
        "ping" => spawn_request(link, id, async { Ok(json!({})) }),
        other => {
            let message = format!("method {other} not found");
            spawn_request(link, id, async move {
                Err(RpcError {
                    code: METHOD_NOT_FOUND,
                    message,
                })
            });
        }
    }
}

fn notification<E: Extension>(served: &Arc<Served<E>>, link: &Link, method: &str, params: Value) {
    match method {
        "notifications/cancelled" => {
            if let Some(id) = params.get("requestId") {
                link.cancel(id);
            }
        }
        EVENT => match serde_json::from_value::<EventNotice>(params) {
            // The Rust SDK's `event` takes agent events only; the session events reach TypeScript
            // extensions through the TS host.
            Ok(EventNotice {
                session_id,
                event: ExtEvent::Agent(event),
            }) if served.manifest.events.contains(&EventName::of(&event)) => {
                let served = Arc::clone(served);
                let host = Host::for_session(link, session_id);
                tokio::spawn(async move { served.ext.event(event, host).await });
            }
            Ok(_) => {}
            Err(error) => link.log("error", &format!("frank/event: {error}")),
        },
        _ => {}
    }
}

/// Runs one request body on its own task. Its abort handle is recorded before the reader reads
/// the next line, so a `notifications/cancelled` that follows always finds it. The wrapper
/// writes the answer only if the entry is still there; a cancelled request has none.
fn spawn_request(
    link: &Link,
    id: Value,
    body: impl Future<Output = Result<Value, RpcError>> + Send + 'static,
) {
    let handler = tokio::spawn(body);
    let key = id.to_string();
    link.running
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key.clone(), handler.abort_handle());
    let link = link.clone();
    tokio::spawn(async move {
        let joined = handler.await;
        if link
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key)
            .is_none()
        {
            return;
        }
        let answer = match joined {
            Ok(answer) => answer,
            Err(error) => Err(RpcError {
                code: INTERNAL_ERROR,
                message: join_failure(error),
            }),
        };
        link.send(&match answer {
            Ok(result) => Message::result(id, result),
            Err(error) => Message::error(id, error.code, error.message),
        });
    });
}

fn join_failure(error: JoinError) -> String {
    match error.try_into_panic() {
        Ok(payload) => payload
            .downcast_ref::<&'static str>()
            .map(|message| message.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "handler panicked".to_owned()),
        Err(_) => "handler was cancelled".to_owned(),
    }
}

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
    }
}

fn invalid_params(error: serde_json::Error) -> RpcError {
    invalid(error.to_string())
}

fn initialize(manifest: &Manifest, params: &Value) -> Result<Value, RpcError> {
    let Some(protocol) = params.get("protocolVersion").and_then(Value::as_str) else {
        return Err(invalid("initialize params need a string protocolVersion"));
    };
    let caps = ExtCaps {
        protocol: PROTOCOL,
        hooks: manifest.hooks.clone(),
        events: manifest.events.clone(),
        commands: manifest.commands.clone(),
        tabs: manifest.tabs.clone(),
        roots: manifest.roots.clone(),
    };
    let caps = serde_json::to_value(caps).expect("the SDK's own capabilities serialize");
    let mut capabilities = json!({
        "logging": {},
        "experimental": { CAPABILITY: caps },
    });
    if !manifest.tools.is_empty() {
        capabilities["tools"] = json!({});
    }
    Ok(json!({
        "protocolVersion": protocol,
        "capabilities": capabilities,
        "serverInfo": { "name": manifest.name, "version": env!("CARGO_PKG_VERSION") },
    }))
}

fn tools_list(manifest: &Manifest) -> Value {
    let tools: Vec<Value> = manifest
        .tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.parameters,
            })
        })
        .collect();
    json!({ "tools": tools })
}

async fn tools_call<E: Extension>(
    served: Arc<Served<E>>,
    link: Link,
    params: Value,
) -> Result<Value, RpcError> {
    let Value::Object(mut params) = params else {
        return Err(invalid("tools/call params must be an object"));
    };
    let Some(Value::String(name)) = params.remove("name") else {
        return Err(invalid("tools/call params need a string name"));
    };
    let arguments = match params.remove("arguments") {
        None => JsonObject::new(),
        Some(Value::Object(arguments)) => arguments,
        Some(_) => return Err(invalid("tools/call params.arguments must be an object")),
    };
    let Some(Value::Object(mut meta)) = params.remove("_meta") else {
        return Err(invalid("tools/call params need a _meta object"));
    };
    let Some(Value::String(session_id)) = meta.remove(META_SESSION_ID) else {
        return Err(invalid("tools/call _meta lacks frank/sessionId"));
    };
    let Some(Value::String(tool_call_id)) = meta.remove(META_TOOL_CALL_ID) else {
        return Err(invalid("tools/call _meta lacks frank/toolCallId"));
    };
    let call_id = meta.get("progressToken").and_then(Value::as_u64);
    let call = ToolCall {
        id: tool_call_id.clone(),
        name,
        arguments,
        arguments_error: None,
        thought_signature: None,
    };
    let host = Host {
        session_id: Arc::from(session_id),
        call_id,
        tool_call_id: Some(tool_call_id),
        link,
    };
    let result = served.ext.call_tool(call, host).await;
    Ok(serde_json::to_value(result).expect("a tool result serializes"))
}

async fn hook_request<E: Extension>(
    served: Arc<Served<E>>,
    link: Link,
    params: Value,
) -> Result<Value, RpcError> {
    let request: HookRequest = serde_json::from_value(params).map_err(invalid_params)?;
    let event = request.input.event();
    if !served.manifest.hooks.contains(&event) {
        return Err(RpcError {
            code: HOOK_NOT_DECLARED,
            message: format!("hook {event:?} is not declared by {}", served.manifest.name),
        });
    }
    let host = Host::for_session(&link, request.session_id);
    let output = served.ext.hook(request.input, host).await;
    Ok(serde_json::to_value(output).expect("a hook output serializes"))
}

async fn command_request<E: Extension>(
    served: Arc<Served<E>>,
    link: Link,
    params: Value,
) -> Result<Value, RpcError> {
    let request: CommandRequest = serde_json::from_value(params).map_err(invalid_params)?;
    if !served
        .manifest
        .commands
        .iter()
        .any(|spec| spec.name == request.name)
    {
        return Err(RpcError {
            code: UNKNOWN_COMMAND,
            message: format!(
                "command {} is not declared by {}",
                request.name, served.manifest.name
            ),
        });
    }
    let host = Host::for_session(&link, request.session_id);
    let reply = served.ext.command(&request.name, &request.args, host).await;
    Ok(serde_json::to_value(reply).expect("a command reply serializes"))
}
