//! The connections lane calls go over: [`exchange`] on a fresh one, and [`exchange_blocking`] on the
//! one `daemon-call` thread, which keeps an idle connection for the read-only ops.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::runtime::Handle;

use super::{CallError, Connector, Wait, client_failure, refused};
use crate::client::{Client, Negotiated};
use crate::commands::entries::Op;
use crate::protocol::{
    ClientRoot, ServerMsg, adapter_scope_refusal, lane_brief_refusal, lane_land_refusal,
};
use crate::transport::LineTransport;

/// The config key that caps one daemon reply line (`rpc.replyMaxBytes` in docs/settings.md).
const REPLY_KEY: &str = "rpc.replyMaxBytes";

/// One connection to a daemon that has answered its hello.
struct Connection {
    client: Client<LineTransport<OwnedReadHalf, OwnedWriteHalf>>,
    negotiated: Negotiated,
}

impl Connection {
    /// Connects and sends the hello, whose answer `hello` bounds.
    async fn dial(
        connector: &Connector,
        hello: Wait,
        max_reply_bytes: usize,
        root: Option<ClientRoot>,
    ) -> Result<Self, CallError> {
        let stream = UnixStream::connect(connector.socket())
            .await
            .map_err(|error| CallError::Transport(connector.no_daemon(&error)))?;
        let (reader, writer) = stream.into_split();
        let mut client = Client::new(LineTransport::from_halves(
            reader,
            writer,
            true,
            max_reply_bytes,
            REPLY_KEY,
        ));
        let negotiated = tokio::time::timeout(hello.left(), client.hello_as(root))
            .await
            .map_err(|_| CallError::NoAnswer {
                what: "hello",
                limit: hello.limit(),
            })?
            .map_err(client_failure)?;
        Ok(Self { client, negotiated })
    }

    /// Sends `op` and reads its answer, which `answer` bounds (`None` waits as long as the daemon
    /// takes). When `needs` names a capability the hello does not name, the op is not sent and the
    /// answer is `None`, so the caller falls back to an older op. An op the daemon cannot take, by
    /// what its hello named, is refused before it is sent. `rooted` says the hello carried a
    /// foreign root.
    async fn send(
        &mut self,
        op: Op,
        answer: Option<Wait>,
        needs: Option<&str>,
        rooted: bool,
    ) -> Result<Option<ServerMsg>, CallError> {
        let Negotiated {
            minor,
            capabilities,
        } = &self.negotiated;
        if rooted && let Some(message) = adapter_scope_refusal(*minor, capabilities) {
            return Err(refused(message));
        }
        if needs.is_some_and(|capability| !capabilities.has(capability)) {
            return Ok(None);
        }
        if let Op::SpawnLane(request) = &op
            && request.goal.is_some()
            && let Some(message) = lane_brief_refusal(*minor, capabilities)
        {
            return Err(refused(message));
        }
        if matches!(op, Op::LaneLand(_))
            && let Some(message) = lane_land_refusal(*minor, capabilities)
        {
            return Err(refused(message));
        }
        let reply = match answer {
            Some(wait) => tokio::time::timeout(wait.left(), self.client.call(op))
                .await
                .map_err(|_| CallError::NoAnswer {
                    what: "answer",
                    limit: wait.limit(),
                })?,
            None => self.client.call(op).await,
        };
        reply.map(Some).map_err(client_failure)
    }
}

/// One call on a fresh connection, through the daemon wire's one client, [`Client`]: the hello,
/// then `op`. `hello` bounds the hello's answer and `answer` bounds the op's answer (`None`
/// waits as long as the daemon takes: a daemon that accepts and never answers hangs a call whose
/// answer is unbounded, as `follow` and `land` are on purpose, because their answers arrive only
/// after a lane or a gate has run). `needs` and the refusals are [`Connection::send`]'s.
pub(super) async fn exchange(
    connector: &Connector,
    op: Op,
    hello: Wait,
    answer: Option<Wait>,
    max_reply_bytes: usize,
    needs: Option<&str>,
    root: Option<ClientRoot>,
) -> Result<Option<ServerMsg>, CallError> {
    let rooted = root.is_some();
    Connection::dial(connector, hello, max_reply_bytes, root)
        .await?
        .send(op, answer, needs, rooted)
        .await
}

/// Whether `op` may go over a kept connection, and so be sent a second time when that connection
/// turns out to be dead. Only reads: after a write fails we cannot know whether the daemon ran
/// it, and a second spawn, send or land would act twice.
fn replayable(op: &Op) -> bool {
    matches!(op, Op::Lanes(_) | Op::Status(_))
}

/// What a kept connection is good for: the daemon it reaches, the root its hello carried and the
/// reply cap it reads with.
#[derive(PartialEq)]
struct Key {
    socket: PathBuf,
    root: Option<ClientRoot>,
    max_reply_bytes: usize,
}

struct Idle {
    key: Key,
    /// Which return to the pool this is, so an older return's timer leaves it alone.
    generation: u64,
    connection: Connection,
}

/// The idle connections, at most one per [`Key`]. Their sockets belong to the `daemon-call`
/// runtime, so only its tasks take or return one.
struct Pool {
    returns: u64,
    idle: Vec<Idle>,
}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    returns: 0,
    idle: Vec::new(),
});

fn pool() -> MutexGuard<'static, Pool> {
    POOL.lock().unwrap_or_else(PoisonError::into_inner)
}

fn take(key: &Key) -> Option<Connection> {
    let mut pool = pool();
    let at = pool.idle.iter().position(|idle| idle.key == *key)?;
    Some(pool.idle.swap_remove(at).connection)
}

/// Keeps `connection` for the next call of `key`, and drops it once it has sat idle for `limit`:
/// the daemon never idle-exits while a connection is open. A second connection of one key is
/// dropped at once.
fn keep(key: Key, connection: Connection, limit: Duration) {
    let generation = {
        let mut pool = pool();
        if pool.idle.iter().any(|idle| idle.key == key) {
            return;
        }
        pool.returns += 1;
        let generation = pool.returns;
        pool.idle.push(Idle {
            key,
            generation,
            connection,
        });
        generation
    };
    tokio::spawn(async move {
        tokio::time::sleep(limit).await;
        self::pool()
            .idle
            .retain(|idle| idle.generation != generation);
    });
}

/// [`exchange`], except that a [`replayable`] op goes over the kept connection when there is one.
/// A kept connection that fails in transport (the daemon restarted or reloaded, a forward was
/// replaced) is dropped and the op is sent once more on a fresh one.
async fn kept_exchange(
    connector: &Connector,
    op: Op,
    hello: Wait,
    answer: Option<Wait>,
    max_reply_bytes: usize,
    needs: Option<&str>,
    root: Option<ClientRoot>,
) -> Result<Option<ServerMsg>, CallError> {
    if !replayable(&op) {
        return exchange(connector, op, hello, answer, max_reply_bytes, needs, root).await;
    }
    let rooted = root.is_some();
    let key = Key {
        socket: connector.socket().to_path_buf(),
        root,
        max_reply_bytes,
    };
    if let Some(mut connection) = take(&key) {
        match connection.send(op.clone(), answer, needs, rooted).await {
            Err(CallError::Transport(_)) => {}
            result => {
                if result.is_ok() {
                    keep(key, connection, hello.limit());
                }
                return result;
            }
        }
    }
    let mut connection =
        Connection::dial(connector, hello, max_reply_bytes, key.root.clone()).await?;
    let result = connection.send(op, answer, needs, rooted).await;
    if result.is_ok() {
        keep(key, connection, hello.limit());
    }
    result
}

fn panicked() -> CallError {
    CallError::Transport("the daemon call thread panicked".to_owned())
}

/// The `daemon-call` thread and the handle of the runtime it runs.
struct CallThread {
    runtime: Handle,
    thread: JoinHandle<()>,
}

/// Starts the `daemon-call` thread, which runs one current-thread runtime for the life of the
/// process.
fn start_call_thread() -> Result<CallThread, CallError> {
    let (ready, started) = mpsc::channel();
    let thread = std::thread::Builder::new()
        .name("daemon-call".to_owned())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => {
                    // The starter is blocked on this channel until the send.
                    let _ = ready.send(Ok(runtime.handle().clone()));
                    runtime.block_on(std::future::pending::<()>());
                }
                Err(error) => {
                    let _ = ready.send(Err(CallError::Transport(format!(
                        "start the daemon call: {error}"
                    ))));
                }
            }
        })
        .map_err(|error| CallError::Transport(format!("start the daemon call thread: {error}")))?;
    let runtime = started.recv().unwrap_or_else(|_| Err(panicked()))?;
    Ok(CallThread { runtime, thread })
}

/// The running `daemon-call` thread's runtime, starting the thread when there is none. Only a
/// started thread is remembered, so after a failed start or a dead thread the next call starts
/// one. The lock is held across the start, so calls made at once share one thread.
fn call_runtime() -> Result<Handle, CallError> {
    static RUNNING: Mutex<Option<CallThread>> = Mutex::new(None);
    let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(call) = &*running
        && !call.thread.is_finished()
    {
        return Ok(call.runtime.clone());
    }
    // A kept connection's socket and timer belong to the runtime that ended.
    pool().idle.clear();
    let call = start_call_thread()?;
    let runtime = call.runtime.clone();
    *running = Some(call);
    Ok(runtime)
}

/// One call run on the `daemon-call` thread, so a caller inside a runtime (a chat's spawner, a
/// daemon's handler) can block on it: a runtime cannot start inside another one. Each call is its
/// own task, so a call with an unbounded answer holds no other back. The arguments are
/// [`exchange`]'s; a [`replayable`] op reuses a kept connection.
pub(super) fn exchange_blocking(
    connector: Connector,
    op: Op,
    hello: Wait,
    answer: Option<Wait>,
    max_reply_bytes: usize,
    needs: Option<&'static str>,
    root: Option<ClientRoot>,
) -> Result<Option<ServerMsg>, CallError> {
    let runtime = call_runtime()?;
    let (done, result) = mpsc::channel();
    runtime.spawn(async move {
        let answered = kept_exchange(
            &connector,
            op,
            hello,
            answer,
            max_reply_bytes,
            needs,
            root,
        )
        .await;
        // The caller is blocked on this channel until the send.
        let _ = done.send(answered);
    });
    // A task that panics drops `done` without sending.
    result.recv().unwrap_or_else(|_| Err(panicked()))
}
