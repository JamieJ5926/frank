//! What a connection answers while it cannot return to the request loop, and the read loop an idle
//! command runs under.

use std::collections::VecDeque;
use std::io;

use frank_rpc::commands;
use frank_rpc::commands::entries::{Op, RpcCommand};
use frank_rpc::protocol::{Request, RpcResponse, ServerMsg};
use frank_rpc::session;
use frank_rpc::transport::Transport;

use crate::registry::Registry;
use crate::server::{Bound, send_owed, wire_error};

/// Polls an idle command's `work` to its end while reading the connection. A foreign `Cancel` runs
/// and a session listing is refused as busy, both at once; every other line is kept in `held`, in
/// order, for the request loop. The end of the stream or an error is kept there too and stops the
/// reading, not the command.
pub(crate) async fn read_while<T: Transport, F: Future>(
    transport: &mut T,
    registry: &Registry,
    bound: Option<&Bound>,
    session: &str,
    held: &mut VecDeque<io::Result<Option<String>>>,
    work: F,
) -> F::Output {
    let mut work = std::pin::pin!(work);
    // An earlier command may already have queued the end of the stream.
    let mut reading = !matches!(held.back(), Some(Ok(None) | Err(_)));
    loop {
        tokio::select! {
            biased;
            output = &mut work => return output,
            line = transport.recv_line(), if reading => match line {
                Ok(Some(line)) => match reply_beside(registry, session, &line) {
                    Some(reply) => {
                        if let Err(error) = send_owed(transport, bound, &reply).await {
                            held.push_back(Err(error));
                            reading = false;
                        }
                    }
                    None => held.push_back(Ok(Some(line))),
                },
                end => {
                    held.push_back(end);
                    reading = false;
                }
            },
        }
    }
}

/// The answer `read_while` gives a line at once, or `None` for a line that waits for the command.
fn reply_beside(registry: &Registry, session: &str, line: &str) -> Option<ServerMsg> {
    let request: Request = serde_json::from_str(line).ok()?;
    match request.op {
        Op::Cancel(cancel) if cancel.session.as_deref() != Some(session) => {
            foreign_cancel(registry, line)
        }
        Op::Sessions(_) => Some(busy(request.id)),
        Op::Rpc(commands::rpc::Rpc { command }) => {
            matches!(session::parse(&command), Ok((_, _, RpcCommand::SessionFiles(_))))
                .then(|| busy(request.id))
        }
        _ => None,
    }
}

fn busy(id: u64) -> ServerMsg {
    wire_error(Some(id), None, "session is busy: a command holds its chat".to_owned())
}

/// The answer to a line read while the connection cannot return to the request loop because a
/// command holds a chat: a `Cancel` of another session runs, and any other request is busy.
pub(crate) fn held_reply(registry: &Registry, line: &str) -> Option<ServerMsg> {
    foreign_cancel(registry, line).or_else(|| {
        let request = serde_json::from_str::<Request>(line).ok()?;
        Some(busy(request.id))
    })
}

/// A daemon request line that stops this session's `!`: `Cancel` for this session (or unnamed),
/// `abort` or `abort_bash`. A `Cancel` that names another session is not one.
pub(crate) fn bash_stop_reply(line: &str, session: &str) -> Option<ServerMsg> {
    let request: Request = serde_json::from_str(line).ok()?;
    match request.op {
        Op::Cancel(cancel) if cancel.session.as_deref().is_none_or(|named| named == session) => {
            Some(ServerMsg::Ok { id: request.id })
        }
        Op::Rpc(commands::rpc::Rpc { command }) => {
            let (parsed_id, kind, command) = session::parse(&command).ok()?;
            if matches!(command, RpcCommand::Abort(_) | RpcCommand::AbortBash(_)) {
                Some(ServerMsg::Rpc {
                    id: request.id,
                    response: RpcResponse::ok(parsed_id, kind.as_str(), None),
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// A `Cancel` that names a session other than the one this connection is running `!` or a command
/// on, or waiting to attach to. It is answered here, because the connection cannot return to the
/// request loop until then, and it must not cancel this run.
fn foreign_cancel(registry: &Registry, line: &str) -> Option<ServerMsg> {
    let request: Request = serde_json::from_str(line).ok()?;
    let Op::Cancel(cancel) = request.op else {
        return None;
    };
    let named = cancel.session?;
    match registry.cancel(Some(named.as_str()), None) {
        Ok(()) => Some(ServerMsg::Ok { id: request.id }),
        Err(error) => Some(wire_error(Some(request.id), None, format!("{error:#}"))),
    }
}
