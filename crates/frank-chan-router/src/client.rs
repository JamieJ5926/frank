//! The daemon end of a channel turn: one session per thread, reached over the daemon socket.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use frank_chan_types::ChanFuture;
use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::commands::open::OpenRequest;
use frank_rpc::protocol::Target;
use frank_types::{AgentEvent, ApprovalMode, AssistantContent, Message, StopReason};

/// The daemon calls a channel turn makes. `attach` and `open` bind the connection to a session;
/// `prompt` runs one turn on the bound session.
pub trait DaemonClient: Send {
    /// Ok(true): the daemon holds `id` and this connection is now attached to it. Ok(false): the daemon does not know `id`.
    fn attach<'a>(&'a mut self, id: &'a str) -> ChanFuture<'a, Result<bool>>;
    /// Opens a new session named `name` with approval mode always-ask, attaches to it, returns its id.
    fn open<'a>(&'a mut self, name: &'a str) -> ChanFuture<'a, Result<String>>;
    /// One user turn on the attached session; returns the assistant's final text.
    fn prompt<'a>(&'a mut self, text: &'a str) -> ChanFuture<'a, Result<String>>;
    /// Ends the turn running on the bound session, if the client has one to end. A turn cut off by a deadline calls this.
    /// The cancel and its redial each give up after `within`, and the client is usable for the next turn whatever it returns.
    fn cancel<'a>(&'a mut self, _within: Duration) -> ChanFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// The daemon connection, held directly.
pub struct RpcDaemon {
    /// The held connection. `None` when a cancel dropped it and its redial failed: the next call dials.
    client: Option<UnixClient>,
    /// The daemon socket, dialled again when the connection is lost.
    socket: PathBuf,
    /// The working directory every session this connection opens starts in.
    cwd: PathBuf,
    /// The session this connection last attached or opened.
    session: Option<String>,
}

impl RpcDaemon {
    /// `cwd` is the session directory: a `Target::Id` is searched under it, so it must not vary per launch.
    pub async fn connect(socket: &Path, cwd: PathBuf) -> Result<Self> {
        Ok(Self {
            client: Some(UnixClient::connect(socket).await?),
            socket: socket.to_path_buf(),
            cwd,
            session: None,
        })
    }

    /// The held connection, or a fresh dial when none is held.
    async fn connection(&mut self) -> Result<UnixClient> {
        match self.client.take() {
            Some(client) => Ok(client),
            None => Ok(UnixClient::connect(&self.socket).await?),
        }
    }
}

/// Ends the turn on `id` from a second connection, giving up after `within`. The connection that
/// sent the prompt is blocked reading its replies, so the cancel cannot use it.
async fn cancel_on(socket: &Path, id: &str, within: Duration) -> Result<()> {
    let cancel = async {
        let mut second = UnixClient::connect(socket).await?;
        second.cancel(Some(id)).await?;
        Ok::<(), anyhow::Error>(())
    };
    tokio::time::timeout(within, cancel)
        .await
        .map_err(|_| anyhow::anyhow!("the cancel did not answer within {} s", within.as_secs_f64()))?
}

/// A connection that failed or closed under a call. A daemon error reply is not a lost connection.
/// A call that gave up at the deadline is an answer the caller shows, not a lost connection.
fn connection_lost(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<ClientError>() {
        Some(ClientError::Io(error)) => !frank_rpc::host::is_call_timeout(error),
        Some(ClientError::Closed) => true,
        _ => false,
    }
}

/// Dials the daemon for a redial after a cancel, giving up after `within`.
async fn dial(socket: &Path, within: Duration) -> Result<UnixClient> {
    match tokio::time::timeout(within, UnixClient::connect(socket)).await {
        Ok(client) => Ok(client?),
        Err(_) => bail!("the redial did not connect within {} s", within.as_secs_f64()),
    }
}

async fn attach(client: &mut UnixClient, cwd: &Path, id: &str) -> Result<bool> {
    if !client.sessions().await?.iter().any(|row| row.id == id) {
        return Ok(false);
    }
    let request = request(cwd, Target::Id { id: id.to_owned() }, None);
    let bound = client.open(request, None).await?;
    Ok(bound.id == id)
}

async fn open(client: &mut UnixClient, cwd: &Path, name: &str) -> Result<String> {
    let request = request(cwd, Target::New, Some(name.to_owned()));
    Ok(client.open(request, None).await?.id)
}

async fn prompt(client: &mut UnixClient, text: &str) -> Result<String> {
    let mut messages: Option<Vec<Message>> = None;
    let turn_error = client
        .prompt(text, &mut |event: AgentEvent| {
            if let AgentEvent::AgentEnd { messages: ended } = event {
                messages = Some(ended);
            }
        })
        .await?;
    if let Some(error) = turn_error {
        bail!(error);
    }
    let Some(ended) = messages else {
        bail!("the turn ended without an agent end event");
    };
    // A provider failure ends the turn with an error reply, not a turn error, so read it here.
    let failed = ended.iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply),
        _ => None,
    });
    if let Some(reply) = failed
        && reply.stop_reason == StopReason::Error
    {
        bail!(
            reply
                .error_message
                .clone()
                .unwrap_or_else(|| "the turn failed".to_owned())
        );
    }
    reply_text(&ended).ok_or_else(|| anyhow!("the turn ended without a text reply"))
}

/// The request every channel session is opened with. Its approval mode is always-ask, which holds every
/// tool call but `todo`, `ask` and `yield` for an approval only when the daemon builds the session with no per-tool allow and no allowing
/// permission hook (docs/rpc.md, Channel sessions). The gate's test `always_ask_holds_or_refuses_every_tool_name`
/// in frank-agent drives that mode; the daemon half is not in this repository.
fn request(cwd: &Path, target: Target, name: Option<String>) -> OpenRequest {
    OpenRequest {
        interactive: false,
        cwd: cwd.to_path_buf(),
        target,
        session_dir: None,
        session_id: None,
        no_session: false,
        model: None,
        trust: None,
        thinking: None,
        approval_mode: Some(ApprovalMode::AlwaysAsk),
        name,
        profile: None,
        build: None,
        max_bytes: None,
        enabled_models: None,
        no_context_files: false,
        no_skills: false,
        no_prompt_templates: false,
        no_themes: false,
        no_extensions: false,
        no_mcp: false,
        offline: false,
        mcp_servers: Vec::new(),
    }
}

/// The text of the last assistant message of a turn. `None` when that message has no text, so a turn that
/// produced no reply is not answered with an empty one.
fn reply_text(messages: &[Message]) -> Option<String> {
    let last = messages.iter().rev().find_map(|message| match message {
        Message::Assistant(reply) => Some(reply),
        _ => None,
    })?;
    let text: String = last
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(part) => Some(part.text.as_str()),
            _ => None,
        })
        .collect();
    (!text.is_empty()).then_some(text)
}

impl DaemonClient for RpcDaemon {
    fn attach<'a>(&'a mut self, id: &'a str) -> ChanFuture<'a, Result<bool>> {
        Box::pin(async move {
            // Until the attach answers, the connection is bound to no session the router can cancel.
            self.session = None;
            let mut client = self.connection().await?;
            let attached = match attach(&mut client, &self.cwd, id).await {
                Err(error) if connection_lost(&error) => {
                    client = UnixClient::connect(&self.socket).await?;
                    attach(&mut client, &self.cwd, id).await
                }
                result => result,
            };
            self.client = Some(client);
            let attached = attached?;
            if attached {
                self.session = Some(id.to_owned());
            }
            Ok(attached)
        })
    }

    fn open<'a>(&'a mut self, name: &'a str) -> ChanFuture<'a, Result<String>> {
        Box::pin(async move {
            self.session = None;
            let mut client = self.connection().await?;
            let opened = match open(&mut client, &self.cwd, name).await {
                Err(error) if connection_lost(&error) => {
                    client = UnixClient::connect(&self.socket).await?;
                    open(&mut client, &self.cwd, name).await
                }
                result => result,
            };
            self.client = Some(client);
            let id = opened?;
            self.session = Some(id.clone());
            Ok(id)
        })
    }

    fn prompt<'a>(&'a mut self, text: &'a str) -> ChanFuture<'a, Result<String>> {
        Box::pin(async move {
            let mut client = self.connection().await?;
            let result = prompt(&mut client, text).await;
            // The new connection is not attached to the session, so a lost prompt is not retried here.
            // The next turn attaches again first, which runs on the reconnected socket.
            if matches!(&result, Err(error) if connection_lost(error)) {
                self.client = Some(UnixClient::connect(&self.socket).await?);
            } else {
                self.client = Some(client);
            }
            result
        })
    }

    fn cancel<'a>(&'a mut self, within: Duration) -> ChanFuture<'a, Result<()>> {
        Box::pin(async move {
            // With no session bound there is no turn to end: the call that timed out was an attach or an
            // open, and only the connection needs dialling again.
            // The cut-off prompt may still have replies in flight on the connection that sent it, so that
            // connection is dropped whatever the cancel returns, and a fresh one is dialled. The redial gets
            // its own `within`: a cancel that used all of it must not leave the redial no time at all.
            self.client = None;
            let outcome = match self.session.take() {
                Some(id) => cancel_on(&self.socket, &id, within).await,
                None => Ok(()),
            };
            // A failed redial leaves no connection held, so the next call dials again rather than reuse one.
            self.client = Some(dial(&self.socket, within).await?);
            outcome
        })
    }
}

