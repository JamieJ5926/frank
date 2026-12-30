//! ACP JSON-RPC over stdio, with each editor session bound to a daemon connection.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;

use anyhow::{Result, anyhow, bail};
use frank_runtime::runtime::SessionFlags;
use frank_runtime::runtime::setup::Setup;
use frank_settings::acp::AcpSettings;
use frank_settings::daemon::DaemonSettings;
use frank_settings::rpc::RpcSettings;
use frank_rpc::commands::stdio::prompt::Prompt;
use frank_rpc::commands::{
    self,
    entries::{Op, RpcCommand},
};
use frank_rpc::host::{Broadcast, Host};
use frank_rpc::jsonl::write_record;
use frank_rpc::port::CompactionFailed;
use frank_rpc::protocol::{
    PROTOCOL_MINOR, PROTOCOL_VERSION, ServerMsg, Target, window_budget,
};
use frank_types::{AgentEvent, AssistantMessageEvent, ImageContent};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::stdin::spawn_reader;

mod replay;
use replay::{replay_update, transcript};

/// The daemon a session's directory belongs to (old `ChatTarget::resolve(..).socket()`).
pub trait DaemonDial {
    /// The socket of the daemon for a session in `cwd`, started first when none answers and `daemon.autoStart` is on.
    fn socket<'a>(&'a self, cwd: &'a Path, model: Option<&'a str>, trust_override: Option<bool>,
        flags: &'a SessionFlags<'a>) -> Pin<Box<dyn Future<Output = Result<PathBuf>> + 'a>>;
}

/// What a session dials its daemon with: the model, trust and flags its first open used, so a reconnect opens the same session the same way.
#[derive(Clone, Copy)]
struct Dial<'a> {
    model: Option<&'a str>,
    trust: Option<bool>,
    flags: SessionFlags<'a>,
}

struct Session {
    host: Host,
    cwd: PathBuf,
    id: String,
    /// The editor's MCP servers, sent again when the session reattaches after a daemon restart.
    mcp_servers: Vec<commands::open::McpServerSpec>,
    /// False after a reconnect failed: the connection may be up while the session is not open on it.
    attached: bool,
}

type Lines = mpsc::Receiver<io::Result<String>>;

/// Runs the editor protocol on stdin and stdout until stdin closes or the process is cancelled.
pub async fn run_acp_mode(
    model: Option<&str>,
    trust: Option<bool>,
    flags: &SessionFlags<'_>,
    cancel: &CancellationToken,
    daemon: &dyn DaemonDial,
) -> Result<()> {
    let acp = Setup::load(trust)?
        .loaded
        .settings
        .get::<AcpSettings>()
        .clone();
    let (tx, lines) = mpsc::channel(acp.stdin_queue_depth);
    spawn_reader(tx, acp.max_record_bytes, "acp.stdinMaxBytes");
    serve_lines(model, trust, flags, cancel, daemon, lines, &mut io::stdout()).await
}

/// The protocol loop over `lines` (one stdin record each) with replies written to `out`. Returns
/// when `lines` closes or `cancel` fires.
pub async fn serve_lines<W: Write>(
    model: Option<&str>,
    trust: Option<bool>,
    flags: &SessionFlags<'_>,
    cancel: &CancellationToken,
    daemon: &dyn DaemonDial,
    mut lines: Lines,
    out: &mut W,
) -> Result<()> {
    let dial = Dial {
        model,
        trust,
        flags: *flags,
    };
    let mut sessions = HashMap::new();
    loop {
        let line = tokio::select! {
            line = lines.recv() => line,
            () = cancel.cancelled() => return Ok(()),
        };
        let Some(line) = line else { return Ok(()) };
        let message = match parse(&line?) {
            Ok(message) => message,
            Err((code, text)) => {
                error(out, Value::Null, code, &text)?;
                continue;
            }
        };
        let id = message.get("id").cloned();
        let method = message["method"].as_str().unwrap_or("");
        let params = &message["params"];
        match method {
            "initialize" => {
                if let Some(id) = id {
                    result(
                        out,
                        id,
                        json!({"protocolVersion": 1, "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true}, "mcpCapabilities": {"http": true, "sse": false}}, "agentInfo": {"name": "frank", "title": "Frank", "version": frank_rpc::daemon::build_id().version}, "authMethods": []}),
                    )?;
                }
            }
            "session/new" => {
                if let Some(id) = id {
                    match open_session(params, None, &dial, daemon).await {
                        Ok((session_id, session)) => {
                            sessions.insert(session_id.clone(), session);
                            result(out, id, json!({"sessionId": session_id}))?;
                        }
                        Err(err) => error(out, id, -32602, &format!("{err:#}"))?,
                    }
                }
            }
            "session/load" => {
                if let Some(id) = id {
                    match params.get("sessionId").and_then(Value::as_str) {
                        None => error(out, id, -32602, "sessionId is required")?,
                        Some(session_id) => {
                            match open_session(params, Some(session_id), &dial, daemon).await {
                                Ok((opened, session)) => {
                                    let history = transcript(&session.host).await;
                                    match history {
                                        Ok(history) => {
                                            for update in history.iter().filter_map(replay_update) {
                                                session_update(out, &opened, update)?;
                                            }
                                            sessions.insert(opened, session);
                                            result(out, id, json!({}))?;
                                        }
                                        Err(err) => error(out, id, -32000, &format!("{err:#}"))?,
                                    }
                                }
                                Err(err) => error(out, id, -32602, &format!("{err:#}"))?,
                            }
                        }
                    }
                }
            }
            "session/prompt" => {
                if let Some(id) = id {
                    let parsed = prompt(params);
                    match parsed {
                        Err(err) => error(out, id, -32602, &err)?,
                        Ok((session_id, message)) => match sessions.get_mut(session_id) {
                            Some(session) => {
                                if session.host.is_closed() || !session.attached {
                                    if let Err(err) = reconnect(session, &dial, daemon).await {
                                        session.attached = false;
                                        error(out, id, -32000, &format!("{err:#}"))?;
                                        continue;
                                    }
                                    session.attached = true;
                                }
                                turn(out, session, session_id, message, id, &mut lines, cancel)
                                    .await?
                            }
                            None => error(out, id, -32602, "Unknown session")?,
                        },
                    }
                }
            }
            "session/close" => {
                if let Some(id) = id {
                    match params.get("sessionId").and_then(Value::as_str) {
                        Some(session_id) if sessions.remove(session_id).is_some() => {
                            result(out, id, json!({}))?
                        }
                        _ => error(out, id, -32602, "Unknown session")?,
                    }
                }
            }
            "session/cancel" => {
                if let Some(id) = id {
                    result(out, id, json!({}))?;
                }
            }
            _ => {
                if let Some(id) = id {
                    error(out, id, -32601, "Method not found")?;
                }
            }
        }
    }
}

fn parse(line: &str) -> std::result::Result<Value, (i64, String)> {
    let value: Value = serde_json::from_str(line).map_err(|e| (-32700, e.to_string()))?;
    if !value.is_object()
        || value.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || value.get("method").and_then(Value::as_str).is_none()
    {
        return Err((-32600, "Invalid JSON-RPC request".into()));
    }
    Ok(value)
}

/// Opens a session in the daemon: a new one, or with `resume` the named one (session/load).
async fn open_session(
    params: &Value,
    resume: Option<&str>,
    dial: &Dial<'_>,
    daemon: &dyn DaemonDial,
) -> Result<(String, Session)> {
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("cwd is required"))?;
    if !cwd.is_absolute() || !cwd.is_dir() {
        bail!("cwd must be an existing absolute directory");
    }
    let mcp_servers = parse_mcp_servers(params)?;
    let setup = Setup::load_in(cwd.clone(), dial.trust)?;
    let socket = daemon.socket(&cwd, dial.model, dial.trust, &dial.flags).await?;
    let host = Host::connect(
        &socket,
        setup
            .loaded
            .settings
            .get::<DaemonSettings>()
            .subscriber_queue_depth,
    )
    .await?;
    let target = match resume {
        Some(wanted) => Target::Id {
            id: wanted.to_owned(),
        },
        None => Target::New,
    };
    let id = handshake_open(&host, &setup, cwd.clone(), dial, target, &mcp_servers).await?;
    if let Some(wanted) = resume.filter(|wanted| *wanted != id) {
        bail!("daemon opened session {id} for {wanted}");
    }
    Ok((
        id.clone(),
        Session {
            host,
            cwd,
            id,
            mcp_servers,
            attached: true,
        },
    ))
}

/// The MCP servers an editor passes in `session/new` or `session/load` (ACP `mcpServers`).
fn parse_mcp_servers(params: &Value) -> Result<Vec<commands::open::McpServerSpec>> {
    let Some(servers) = params.get("mcpServers") else {
        return Ok(Vec::new());
    };
    let servers = servers
        .as_array()
        .ok_or_else(|| anyhow!("mcpServers must be an array"))?;
    servers.iter().map(parse_mcp_server).collect()
}

/// One ACP MCP server: a stdio server is `{name, command, args, env}` and an HTTP server is
/// `{type: "http", name, url, headers}`, with `env` and `headers` as `{name, value}` lists. SSE is not
/// spoken by Frank's MCP client, so it is refused.
fn parse_mcp_server(server: &Value) -> Result<commands::open::McpServerSpec> {
    let name = server
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("MCP server name is required"))?
        .to_owned();
    match server.get("type").and_then(Value::as_str) {
        None | Some("stdio") => {
            let command = server
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("MCP server {name} requires command"))?
                .to_owned();
            let args = match server.get("args") {
                None => Vec::new(),
                Some(args) => args
                    .as_array()
                    .ok_or_else(|| anyhow!("MCP server {name} args must be an array"))?
                    .iter()
                    .map(|arg| {
                        arg.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| anyhow!("MCP server {name} args must be strings"))
                    })
                    .collect::<Result<Vec<_>>>()?,
            };
            let env = name_values(server, "env", &name)?;
            Ok(commands::open::McpServerSpec::Stdio {
                name,
                command,
                args,
                env,
            })
        }
        Some("http") => {
            let url = server
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("MCP server {name} requires url"))?
                .to_owned();
            let headers = name_values(server, "headers", &name)?;
            Ok(commands::open::McpServerSpec::Http { name, url, headers })
        }
        Some(other) => bail!("MCP server {name} transport {other} is not supported"),
    }
}

/// The `{name, value}` list at `key` of an ACP MCP server, as a map. Absent is empty.
fn name_values(server: &Value, key: &str, name: &str) -> Result<BTreeMap<String, String>> {
    let Some(pairs) = server.get(key) else {
        return Ok(BTreeMap::new());
    };
    let pairs = pairs
        .as_array()
        .ok_or_else(|| anyhow!("MCP server {name} {key} must be an array"))?;
    pairs
        .iter()
        .map(|pair| {
            match (
                pair.get("name").and_then(Value::as_str),
                pair.get("value").and_then(Value::as_str),
            ) {
                (Some(key_name), Some(value)) => Ok((key_name.to_owned(), value.to_owned())),
                _ => bail!("MCP server {name} {key} entries need name and value"),
            }
        })
        .collect()
}

/// Reopens the session's daemon after the daemon restarted: dials it again, which starts one when
/// none answers, then attaches the same session id.
async fn reconnect(session: &mut Session, dial: &Dial<'_>, daemon: &dyn DaemonDial) -> Result<()> {
    let setup = Setup::load_in(session.cwd.clone(), dial.trust)?;
    let socket = daemon.socket(&session.cwd, dial.model, dial.trust, &dial.flags).await?;
    session.host.rejoin(&socket).await?;
    let id = handshake_open(
        &session.host,
        &setup,
        session.cwd.clone(),
        dial,
        Target::Id {
            id: session.id.clone(),
        },
        &session.mcp_servers,
    )
    .await?;
    if id != session.id {
        bail!("daemon reopened session {} as {id}", session.id);
    }
    Ok(())
}

/// Hello, then open the session at `target`; returns the daemon's session id.
async fn handshake_open(
    host: &Host,
    setup: &Setup,
    cwd: PathBuf,
    dial: &Dial<'_>,
    target: Target,
    mcp_servers: &[commands::open::McpServerSpec],
) -> Result<String> {
    let capabilities = match host
        .call(Op::Hello(commands::hello::Hello {
            protocol: PROTOCOL_VERSION,
            minor: PROTOCOL_MINOR,
            machine: None,
            token: None,
            headless: false,
            observer: false,
            client_root: None,
        }))
        .await?
    {
        ServerMsg::Hello { capabilities, .. } => capabilities,
        other => bail!("daemon handshake failed: {other:?}"),
    };
    let asked = setup.loaded.settings.get::<RpcSettings>().attach_max_bytes;
    let max_bytes = window_budget(&capabilities, asked);
    let flags = &dial.flags;
    let request = commands::open::OpenRequest {
        cwd,
        target,
        session_dir: flags.session_dir.map(PathBuf::from),
        session_id: flags.session_id.map(str::to_owned),
        no_session: flags.no_session,
        model: dial.model.map(str::to_owned),
        trust: dial.trust,
        thinking: flags.overrides.thinking,
        approval_mode: flags.overrides.approval_mode,
        name: None,
        profile: setup.profile_override.clone(),
        interactive: false,
        build: None,
        max_bytes,
        enabled_models: flags.overrides.enabled_models.clone(),
        no_context_files: flags.overrides.no_context_files,
        no_skills: flags.overrides.no_skills,
        no_prompt_templates: flags.overrides.no_prompt_templates,
        no_themes: flags.overrides.no_themes,
        no_extensions: flags.overrides.no_extensions,
        no_mcp: flags.overrides.no_mcp,
        offline: flags.overrides.offline,
        mcp_servers: mcp_servers.to_vec(),
    };
    match host.call(Op::Open(request)).await? {
        ServerMsg::Attached { session, .. } => Ok(session.id),
        ServerMsg::Error { message, .. } => bail!("{message}"),
        other => bail!("daemon did not open session: {other:?}"),
    }
}

fn prompt(params: &Value) -> std::result::Result<(&str, Prompt), String> {
    let session = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("sessionId is required")?;
    let blocks = params
        .get("prompt")
        .and_then(Value::as_array)
        .ok_or("prompt must be an array")?;
    let mut text = String::new();
    let mut images = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let part = block
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or("text block requires text")?;
                text.push_str(part);
            }
            Some("image") => {
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or("image block requires data")?;
                let mime_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .ok_or("image block requires mimeType")?;
                images.push(ImageContent {
                    data: data.to_owned(),
                    mime_type: mime_type.to_owned(),
                });
            }
            Some("resource") => {
                let part = block
                    .get("resource")
                    .and_then(|resource| resource.get("text"))
                    .and_then(Value::as_str)
                    .ok_or("resource block requires resource.text")?;
                text.push_str(part);
            }
            _ => return Err("Only text prompt blocks are supported".into()),
        }
    }
    if text.trim().is_empty() && images.is_empty() {
        return Err("prompt must not be empty".into());
    }
    Ok((
        session,
        Prompt {
            message: text,
            images,
            streaming_behavior: None,
            client_id: None,
            source: frank_types::hook::PromptSource::Interactive,
        },
    ))
}

async fn turn<W: Write>(
    out: &mut W,
    session: &mut Session,
    session_id: &str,
    prompt: Prompt,
    id: Value,
    lines: &mut Lines,
    cancel: &CancellationToken,
) -> Result<()> {
    let accepted = session.host.call(Op::Rpc(commands::rpc::Rpc {
        command: serde_json::to_string(&RpcCommand::Prompt(prompt))?,
    }));
    tokio::pin!(accepted);
    let mut answered = false;
    let mut cancelled = false;
    // The turn the reply named: the one this prompt started or joined.
    let mut ours: Option<String> = None;
    loop {
        tokio::select! {
            response = &mut accepted, if !answered => {
                answered = true;
                let response = match response {
                    Ok(response) => response,
                    Err(err) => { error(out, id, -32000, &err.to_string())?; return Ok(()); }
                };
                match response {
                    ServerMsg::Rpc { response, .. } if response.success => {
                        ours = response.data.as_ref().and_then(|data| data["turn"].as_str()).map(str::to_owned);
                    },
                    ServerMsg::Rpc { response, .. } => { error(out, id, -32000, response.error.as_deref().unwrap_or("Prompt refused"))?; return Ok(()); },
                    ServerMsg::Error { message, .. } => { error(out, id, -32000, &message)?; return Ok(()); },
                    other => { error(out, id, -32603, &format!("Unexpected daemon reply: {other:?}"))?; return Ok(()); }
                }
            }
            // Waits for the reply, which names the turn a turn end must match (see ends_turn).
            broadcast = session.host.next_broadcast(), if answered => match broadcast {
                Some(Broadcast::Event(event)) => emit_event(out, session_id, *event)?,
                Some(Broadcast::TurnEnded { turn, error: Some(message) }) if !cancelled && ends_turn(ours.as_deref(), &turn) => { if let Some(f) = CompactionFailed::from_error_text(&message) { eprintln!("frank: warning: {f}"); result(out, id, json!({"stopReason": "end_turn"}))?; } else { error(out, id, -32000, &message)?; } return Ok(()); },
                Some(Broadcast::TurnEnded { turn, .. }) if ends_turn(ours.as_deref(), &turn) => { result(out, id, json!({"stopReason": if cancelled { "cancelled" } else { "end_turn" }}))?; return Ok(()); },
                // The end of an earlier turn: a dropped send or a cut left it running on the daemon.
                Some(Broadcast::TurnEnded { .. }) => {},
                // The events this client missed are gone, so its view is stale. The prompt ends here and was not retried; the next prompt reattaches the session as a reconnect does.
                Some(Broadcast::Resync { missed }) => {
                    session.attached = false;
                    error(out, id, -32603, &format!("the daemon dropped {missed} events for this session, so the client's view is stale and the session's state must be read again; the accepted prompt was not retried"))?;
                    return Ok(());
                },
                None => { error(out, id, -32603, "Daemon disconnected")?; return Ok(()); },
                _ => {},
            },
            line = lines.recv() => {
                let Some(line) = line else { let _ = session.host.call(Op::Cancel(commands::cancel::Cancel { session: None })).await; return Ok(()); };
                let request = match parse(&line?) { Ok(request) => request, Err((code, text)) => { error(out, Value::Null, code, &text)?; continue; } };
                let request_id = request.get("id").cloned();
                if request["method"] == "session/cancel" && request["params"]["sessionId"] == session_id {
                    cancelled = true;
                    let _ = session.host.call(Op::Cancel(commands::cancel::Cancel { session: None })).await;
                    if let Some(request_id) = request_id { result(out, request_id, json!({}))?; }
                } else if let Some(request_id) = request_id { error(out, request_id, -32000, "A prompt is already running")?; }
            },
            () = cancel.cancelled(), if !cancelled => {
                cancelled = true;
                let _ = session.host.call(Op::Cancel(commands::cancel::Cancel { session: None })).await;
            }
        }
    }
}

/// Whether a turn's end is the one the prompt's reply named. A reply that names no turn takes the next end.
fn ends_turn(ours: Option<&str>, turn: &str) -> bool {
    ours.is_none_or(|ours| ours == turn)
}

fn emit_event<W: Write>(out: &mut W, session: &str, event: AgentEvent) -> io::Result<()> {
    let update = match event {
        AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::TextDelta { delta, .. },
        } => Some(
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": delta}}),
        ),
        AgentEvent::MessageUpdate {
            event: AssistantMessageEvent::ThinkingDelta { delta, .. },
        } => Some(
            json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": delta}}),
        ),
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args,
            ..
        } => Some(
            json!({"sessionUpdate": "tool_call", "toolCallId": tool_call_id, "title": tool_name, "status": "in_progress", "rawInput": args}),
        ),
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            result,
            ..
        } => Some(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": tool_call_id, "status": if result.is_error { "failed" } else { "completed" }, "rawOutput": result}),
        ),
        _ => None,
    };
    if let Some(update) = update {
        session_update(out, session, update)?;
    }
    Ok(())
}

/// Writes one `session/update` notification for `session`: the envelope every update shares.
fn session_update<W: Write>(out: &mut W, session: &str, update: Value) -> io::Result<()> {
    write_record(
        out,
        &json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": update}}),
    )
}

fn result<W: Write>(out: &mut W, id: Value, value: Value) -> io::Result<()> {
    write_record(
        out,
        &json!({"jsonrpc": "2.0", "id": id, "result": value}),
    )
}
fn error<W: Write>(out: &mut W, id: Value, code: i64, message: &str) -> io::Result<()> {
    write_record(
        out,
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
    )
}
