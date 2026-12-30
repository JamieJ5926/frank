//! The portal's link to the daemon. A call opens one connection, makes its request and closes it. An
//! attach keeps one open for a reader that follows a session. Each runs on its own current-thread
//! runtime, so a page handler stays plain blocking code.

use std::path::{Path, PathBuf};
use std::time::Duration;

use frank_rpc::client::{ClientError, UnixClient};
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::rpc::Rpc;
use frank_rpc::protocol::{ServerMsg, SessionSnapshot};
use serde_json::Value;

use super::Refusal;

const NOT_RUNNING: &str = "Frank is not running.";
const SILENT: &str = "Frank did not answer in time.";
const CLOSED: &str = "Frank stopped sending to this chat.";
const UNEXPECTED: &str = "Frank sent an answer this page does not expect.";

pub struct DaemonLink {
    socket: PathBuf,
    timeout: Duration,
}

/// A connection bound to one session, with its reader. Its runtime lives as long as the reader.
pub struct Attached {
    runtime: tokio::runtime::Runtime,
    client: UnixClient,
    timeout: Duration,
}

impl DaemonLink {
    pub fn new(socket: PathBuf, timeout: Duration) -> DaemonLink {
        DaemonLink { socket, timeout }
    }

    /// One connection and one call. The whole exchange waits at most the timeout.
    pub fn call(&self, op: Op) -> Result<ServerMsg, Refusal> {
        let runtime = runtime()?;
        match runtime.block_on(async {
            tokio::time::timeout(self.timeout, exchange(&self.socket, op)).await
        }) {
            Ok(Ok(message)) => Ok(message),
            Ok(Err(error)) => Err(refusal(error)),
            Err(_) => Err(Refusal::Down(SILENT.to_owned())),
        }
    }

    /// [`call`](Self::call) for an op only a daemon that names `capability` can read: `None`, with
    /// nothing sent, when this one does not name it.
    pub fn call_if(&self, op: Op, capability: &str) -> Result<Option<ServerMsg>, Refusal> {
        let runtime = runtime()?;
        match runtime.block_on(async {
            tokio::time::timeout(self.timeout, exchange_if(&self.socket, op, capability)).await
        }) {
            Ok(Ok(message)) => Ok(message),
            Ok(Err(error)) => Err(refusal(error)),
            Err(_) => Err(Refusal::Down(SILENT.to_owned())),
        }
    }

    /// A connection bound to `session` as an observer, with the session's snapshot. It is sent no
    /// ask and is not counted as attached, so a chat it reads waits for the answer from the
    /// inbox, as one with no client at all does. The connection is the reader's: it is read
    /// through [`Attached`].
    pub fn attach(
        &self,
        session: &str,
        max_bytes: Option<usize>,
    ) -> Result<(SessionSnapshot, Attached), Refusal> {
        let runtime = runtime()?;
        let opened = runtime.block_on(async {
            tokio::time::timeout(self.timeout, open(&self.socket, session, max_bytes)).await
        });
        let (client, snapshot) = match opened {
            Ok(Ok(opened)) => opened,
            Ok(Err(error)) => return Err(refusal(error)),
            Err(_) => return Err(Refusal::Down(SILENT.to_owned())),
        };
        Ok((
            snapshot,
            Attached {
                runtime,
                client,
                timeout: self.timeout,
            },
        ))
    }
}

impl Attached {
    /// The next message the daemon sends this session, or `None` when `wait` passes with none.
    pub fn next(&mut self, wait: Duration) -> Result<Option<ServerMsg>, Refusal> {
        let client = &mut self.client;
        match self
            .runtime
            .block_on(async { tokio::time::timeout(wait, client.next_msg()).await })
        {
            Err(_) => Ok(None),
            Ok(Ok(Some(message))) => Ok(Some(message)),
            Ok(Ok(None)) => Err(Refusal::Down(CLOSED.to_owned())),
            Ok(Err(error)) => Err(refusal(error)),
        }
    }

    /// One stdio command against the bound session. The answer's `data`, or the refusal the
    /// session gave.
    pub fn rpc(&mut self, line: &str) -> Result<Value, Refusal> {
        let op = Op::Rpc(Rpc {
            command: line.to_owned(),
        });
        let client = &mut self.client;
        let reply = self
            .runtime
            .block_on(async { tokio::time::timeout(self.timeout, client.call(op)).await });
        match reply {
            Err(_) => Err(Refusal::Down(SILENT.to_owned())),
            Ok(Err(error)) => Err(refusal(error)),
            Ok(Ok(ServerMsg::Rpc { response, .. })) if response.success => {
                Ok(response.data.unwrap_or(Value::Null))
            }
            Ok(Ok(ServerMsg::Rpc { response, .. })) => Err(Refusal::Bad(
                response.error.unwrap_or_else(|| UNEXPECTED.to_owned()),
            )),
            Ok(Ok(_)) => Err(Refusal::Down(UNEXPECTED.to_owned())),
        }
    }
}

async fn exchange(socket: &Path, op: Op) -> Result<ServerMsg, ClientError> {
    let mut client = UnixClient::connect(socket).await?;
    client.hello().await?;
    client.call(op).await
}

async fn exchange_if(
    socket: &Path,
    op: Op,
    capability: &str,
) -> Result<Option<ServerMsg>, ClientError> {
    let mut client = UnixClient::connect(socket).await?;
    if !client.hello().await?.capabilities.has(capability) {
        return Ok(None);
    }
    client.call(op).await.map(Some)
}

async fn open(
    socket: &Path,
    session: &str,
    max_bytes: Option<usize>,
) -> Result<(UnixClient, SessionSnapshot), ClientError> {
    let mut client = UnixClient::connect(socket).await?.observer();
    let snapshot = client.attach(session, max_bytes).await?;
    Ok((client, snapshot))
}

fn runtime() -> Result<tokio::runtime::Runtime, Refusal> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|error| Refusal::Down(format!("Frank could not open a connection: {error}")))
}

/// The plain sentence a page is shown for a failed daemon exchange.
fn refusal(error: ClientError) -> Refusal {
    match error {
        ClientError::NotRunning => Refusal::Down(NOT_RUNNING.to_owned()),
        ClientError::Daemon { message, .. } => Refusal::Bad(message),
        other => Refusal::Down(format!("Frank did not answer: {other}")),
    }
}
