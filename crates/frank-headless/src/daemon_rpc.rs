//! `frank daemon rpc`: the stdio rpc mode run against a daemon session. Each `RpcCommand` line on
//! stdin goes to the daemon as `Op::Rpc`; each response and every event of the bound session comes
//! back on stdout as one JSON line, so the session is the daemon's and the panel shows it.
//!
//! Source: pi `packages/coding-agent/src/modes/rpc/rpc-mode.ts@746d995` for the command and response
//! lines, `crates/frank-modes/src/rpc.rs` for the framing, and `attach.rs` for the stdin reader and
//! the event lines. The reader and the writer share one connection, so the read side is the
//! transport's own cancel-safe `recv_line`: a `select!` between stdin and the daemon cannot lose a
//! half-read reply.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::thread;

use anyhow::{Result, anyhow};
use frank_rpc::commands::{self, entries::Op};
use frank_rpc::jsonl::{JsonlLines, write_record};
use frank_rpc::protocol::{RpcResponse, ServerMsg};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

/// `frank daemon rpc`: run stdin's commands on the session the caller opened on `client`, until
/// stdin closes and any turn it started has ended. `max_record_bytes` and `stdin_queue_depth` are the `rpc`
/// settings the caller read.
pub async fn run(
    mut client: frank_rpc::client::UnixClient,
    max_record_bytes: usize,
    stdin_queue_depth: usize,
) -> Result<()> {
    let (lines_tx, lines) = mpsc::channel(stdin_queue_depth);
    thread::spawn(move || {
        let mut reader = JsonlLines::new(io::stdin().lock(), max_record_bytes, "rpc.stdinMaxBytes");
        loop {
            let next = reader.next_line();
            let last = !matches!(next, Ok(Some(_)));
            if lines_tx.blocking_send(next).is_err() || last {
                break;
            }
        }
    });

    match pump(&mut client, lines).await {
        Err(error) if is_closed_pipe(&error) => Ok(()),
        other => other,
    }
}

/// The loop: a command line goes out as soon as it is read, a reply or an event comes out as soon
/// as the daemon sends it. The loop ends when stdin has closed and no turn or command is
/// outstanding, failing the run if any turn it saw ended with an error. A daemon close with a turn
/// or a command outstanding is an error: the turn or the commands did not finish through this
/// client.
async fn pump(
    client: &mut frank_rpc::client::UnixClient,
    mut lines: mpsc::Receiver<io::Result<Option<String>>>,
) -> Result<()> {
    // The id each sent command was given by the daemon's protocol, with the rpc `id` and `type` the
    // line carried, so a failure the daemon answers without a response can still be written as one.
    let mut pending: HashMap<u64, (Option<Value>, String)> = HashMap::new();
    let mut turn = Turn::Idle;
    let mut stdin_open = true;
    let mut turn_failure: Option<String> = None;
    loop {
        tokio::select! {
            next = lines.recv(), if stdin_open => match next {
                None | Some(Ok(None)) => stdin_open = false,
                Some(Err(error)) => return Err(error.into()),
                Some(Ok(Some(line))) if line.trim().is_empty() => {}
                Some(Ok(Some(line))) => {
                    let fields = command_fields(&line);
                    let id = client.send(Op::Rpc(commands::rpc::Rpc { command: line })).await?;
                    pending.insert(id, fields);
                }
            },
            message = client.next_msg() => match message? {
                None => {
                    return match &turn {
                        Turn::Idle if pending.is_empty() => finished(turn_failure),
                        Turn::Idle => Err(anyhow!(
                            "the daemon closed the connection with {} command(s) unanswered",
                            pending.len()
                        )),
                        Turn::Accepted(id) | Turn::Running(id) => Err(anyhow!(
                            "the daemon closed the connection while turn {id} was outstanding; the turn did not finish through this client"
                        )),
                    };
                }
                Some(ServerMsg::Rpc { id, response }) => {
                    pending.remove(&id);
                    if let Some(started) = accepted_turn(&response) {
                        turn = Turn::Accepted(started.to_owned());
                    }
                    emit(&response)?;
                }
                Some(ServerMsg::Event { event }) => emit(&event)?,
                Some(message @ (ServerMsg::Ask { .. } | ServerMsg::AskClosed { .. })) => {
                    emit(&message)?;
                }
                Some(ServerMsg::Status { status, .. }) => turn = turn.status(status.turn),
                Some(ServerMsg::TurnEnded { turn: ended, error }) => {
                    let notice = frank_rpc::port::CompactionFailed::is_notice(&error);
                    if let Some(error) = &error {
                        emit(&TurnError { turn: &ended, error })?;
                        if turn_failure.is_none() && !notice {
                            turn_failure = Some(error.clone());
                        }
                    }
                    turn = turn.ended(&ended);
                }
                Some(ServerMsg::Error { id: Some(id), message, .. }) => {
                    let Some((rpc_id, command)) = pending.remove(&id) else {
                        return Err(anyhow!(message));
                    };
                    emit(&RpcResponse::failed(rpc_id, command, message))?;
                }
                Some(ServerMsg::Error { id: None, message, .. }) => return Err(anyhow!(message)),
                Some(_) => {}
            }
        }
        if !stdin_open && matches!(turn, Turn::Idle) && pending.is_empty() {
            return finished(turn_failure);
        }
    }
}

/// Ends the run: a turn that ended with an error fails the command, as it fails print and json
/// modes.
fn finished(turn_failure: Option<String>) -> Result<()> {
    match turn_failure {
        Some(error) => Err(anyhow!(error)),
        None => Ok(()),
    }
}

/// The turn `pump` waits on. The prompt reply names the turn the daemon started (`Accepted`). The
/// status broadcasts for that turn follow the reply on the connection, so the turn is `Running` once
/// a status names it. A status with no turn, or the turn's `TurnEnded`, returns it to `Idle`.
#[derive(Debug, PartialEq, Eq)]
enum Turn {
    Idle,
    Accepted(String),
    Running(String),
}

impl Turn {
    /// The daemon's status names `current`, the turn it has queued or running, or none.
    fn status(self, current: Option<String>) -> Self {
        match (self, current) {
            (Turn::Accepted(accepted), Some(current)) if accepted == current => {
                Turn::Running(current)
            }
            (Turn::Idle, Some(current)) => Turn::Running(current),
            (Turn::Running(_), None) => Turn::Idle,
            (other, _) => other,
        }
    }

    /// `turn` ended. Only the turn this client waits on counts; another client's end leaves it.
    fn ended(self, turn: &str) -> Self {
        let waited = match &self {
            Turn::Accepted(id) | Turn::Running(id) => id == turn,
            Turn::Idle => false,
        };
        if waited { Turn::Idle } else { self }
    }
}

/// The turn a prompt reply names. Only a successful `prompt` reply carries `data.turn`.
fn accepted_turn(response: &RpcResponse) -> Option<&str> {
    if !response.success {
        return None;
    }
    response.data.as_ref()?.get("turn")?.as_str()
}

/// The line for a turn of the bound session that ended with an error.
#[derive(Serialize)]
#[serde(tag = "type", rename = "turn_ended")]
struct TurnError<'a> {
    turn: &'a str,
    error: &'a str,
}

/// One record on stdout, flushed. A write error is returned as is, so [`is_closed_pipe`] can see
/// whether the reader went away.
fn emit<T: Serialize + ?Sized>(value: &T) -> io::Result<()> {
    write_record(&mut io::stdout(), value)
}

/// A reader that closed the pipe ends the command quietly; any other write error is the result.
fn is_closed_pipe(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == ErrorKind::BrokenPipe)
}

/// The `id` and `type` a stdin line carries. A line that is not a JSON object carries neither: the
/// daemon answers it with its own parse error response, and the empty fields are never written.
pub fn command_fields(line: &str) -> (Option<Value>, String) {
    match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(fields)) => (
            fields.get("id").cloned(),
            fields
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        ),
        _ => (None, String::new()),
    }
}
