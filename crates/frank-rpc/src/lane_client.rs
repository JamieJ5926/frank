//! The daemon lane client: asks the daemon for a lane, follows it to its terminal row, and
//! cancels or steers it. This is what a `task` call spawns its children on, so no mode runs a
//! child in-process.
//!
//! Source: old Frank `crates/frank_chat/src/daemon_lane.rs` at earlier Frank b134a9536. Reshaped:
//! the v2 wire has no per-run event stream for a lane, so the terminal state and the report come
//! from the lane's own row (`Op::Lanes`), which is also what makes a re-attach after a daemon
//! restart a plain poll rather than a keyed replay.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use frank_lanes::children::{
    LaneProgress, LaneReport, LaneSpawn, LaneSpawnError, LaneSpawner, RunningLane, SpawnBudget,
    SpawnedLane,
};
use frank_types::{LaneState, LaneTrigger};

use crate::client::ClientError;
use crate::commands::entries::Op;
use crate::commands::spawn_lane::SpawnLaneRequest;
use crate::commands::status::Status;
use crate::commands::{lane_amend, lane_cancel, lane_land, lane_send, lanes};
use crate::daemon::DaemonPaths;
use crate::protocol::{ClientRoot, ErrorCode, LaneBudget, LaneRow, LaneTarget, RowKind, ServerMsg};
use crate::transport::{is_bad_record, refusal_as_bad_record};

#[path = "lane_client_wait.rs"]
mod lane_client_wait;
use lane_client_wait::Wait;
#[path = "lane_client_conn.rs"]
mod lane_client_conn;
use lane_client_conn::{exchange, exchange_blocking};
#[path = "lane_client_follow.rs"]
mod lane_client_follow;

/// The folder under a daemon's directory that keeps the cancels it did not answer, one JSON file each.
/// The daemon applies and removes them at its next start, before it resumes lanes.
pub const OWED_CANCELS_DIR: &str = "owed-cancels";

/// One cancel this machine's daemon did not answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct OwedCancel {
    pub lane: String,
    /// The asking session, for the same owner check a live cancel gets.
    pub session: Option<String>,
    /// Unix seconds of the ask: a lane admitted later only shares the id.
    pub asked_at: u64,
}

/// Where a lane call reaches its daemon. Both variants are a Unix socket on this machine: a peer's
/// is the local end of the forward that carries its daemon's socket here, so a call never learns
/// whether the daemon is local. The variant only names the daemon in an error, so a dead forward
/// is never reported as "no daemon".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connector {
    /// This machine's own daemon.
    Local(PathBuf),
    /// The peer machine `name`, through its forward's local socket.
    Peer { name: String, socket: PathBuf },
}

impl Connector {
    pub fn socket(&self) -> &Path {
        match self {
            Self::Local(socket) | Self::Peer { socket, .. } => socket,
        }
    }

    /// The message for a connect that failed: it names the daemon, so a dead forward is never
    /// reported as "no daemon".
    fn no_daemon(&self, error: &io::Error) -> String {
        match self {
            Self::Local(socket) => format!("no daemon at {}: {error}", socket.display()),
            Self::Peer { name, socket } => {
                format!("no daemon on peer {name} at {}: {error}", socket.display())
            }
        }
    }
}

/// One daemon's lanes, as a `task` call sees them.
pub struct LaneClient {
    connector: Connector,
    /// How long the daemon may take to answer one lane call.
    timeout: Duration,
    /// The most bytes one daemon reply line may hold, from `rpc.replyMaxBytes`.
    max_reply_bytes: usize,
    /// How long `follow` sleeps between `lanes` polls of a daemon that does not name `lane_follow`,
    /// and between re-asks for a Running answer, from `lanes.followPollMs`.
    poll: Duration,
    /// How long `follow` redials a daemon whose connection was cut, twice `daemon.startTimeoutMs`.
    reattach: Duration,
    /// The foreign harness this client speaks for, sent on every hello it makes. None for a client
    /// that is not a foreign root.
    root: Option<ClientRoot>,
    /// Where an unanswered cancel is kept. None for a peer's daemon, whose directory is not here.
    owed_cancels: Option<PathBuf>,
}

impl LaneClient {
    /// The lanes of the daemon at `paths`.
    pub fn new(
        paths: &DaemonPaths,
        timeout: Duration,
        max_reply_bytes: usize,
        poll: Duration,
        reattach: Duration,
    ) -> Self {
        let mut client = Self::with_connector(
            Connector::Local(paths.socket()),
            timeout,
            max_reply_bytes,
            poll,
            reattach,
        );
        client.owed_cancels = Some(paths.dir().join(OWED_CANCELS_DIR));
        client
    }

    pub fn with_connector(
        connector: Connector,
        timeout: Duration,
        max_reply_bytes: usize,
        poll: Duration,
        reattach: Duration,
    ) -> Self {
        Self {
            connector,
            timeout,
            max_reply_bytes,
            poll,
            reattach,
            root: None,
            owed_cancels: None,
        }
    }

    /// The socket a call connects to, so a mode can tell "no daemon" from a real failure.
    pub fn socket(&self) -> PathBuf {
        self.connector.socket().to_path_buf()
    }

    /// Lands `lane` through the daemon, which gates it first, and returns the head it landed at. The
    /// answer waits as long as the daemon takes, since the gate runs before it; only the hello is
    /// bounded by the call's timeout. A daemon that does not name `CAP_LANE_LAND` is refused before the
    /// op is sent.
    pub fn land(&self, lane: &str) -> Result<String, String> {
        let answer = exchange_blocking(
            self.connector.clone(),
            Op::LaneLand(lane_land::LaneLand {
                lane: lane.to_owned(),
            }),
            Wait::Each(self.timeout),
            None,
            self.max_reply_bytes,
            None,
            self.root.clone(),
        )
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "the daemon closed the connection before answering".to_owned())?;
        match answer {
            ServerMsg::LaneLanded { head, .. } => Ok(head),
            ServerMsg::Error { message, .. } => Err(message),
            other => Err(format!("expected a landed reply, got {other:?}")),
        }
    }

    /// One lane's row by id: the daemon answers from its roster, then its archive, so a settled lane
    /// past `lanes.keepSettled` still resolves.
    fn lane_row(&self, lane: &str) -> Result<Option<LaneRow>, String> {
        match request(
            self,
            Op::Lanes(lanes::Lanes {
                lane: Some(lane.to_owned()),
                running_or_under: None,
            }),
        )? {
            ServerMsg::Lanes { lanes, .. } => Ok(find_lane(lanes, lane)),
            other => Err(format!("lane {lane}: unexpected lanes reply {other:?}")),
        }
    }
}

/// The row of `lane` in a lanes reply: a lane, not a job row that shares its id.
fn find_lane(lanes: Vec<LaneRow>, lane: &str) -> Option<LaneRow> {
    lanes
        .into_iter()
        .find(|row| row.kind == RowKind::Lane && row.lane == lane)
}

/// A lane's progress as a `task` wait reads it: its own stalled flag, never the blocked-wait mark.
fn progress_of(row: &LaneRow) -> LaneProgress {
    LaneProgress {
        model: row.model.clone(),
        turns: row.turns.unwrap_or(0),
        tools: row.tools.unwrap_or(0),
        last_tool: row.last_tool.clone(),
        transcript: row.transcript.clone(),
        action: Some(row.action.clone()).filter(|word| !word.is_empty()),
        tokens: row.tokens,
        state: row.state,
        stalled: row.own_stalled,
        inflight_since: row.inflight_since,
        tool_since: row.tool_since,
        active_tool: row.active_tool.clone(),
        activity_word: row
            .activity
            .as_ref()
            .map(|activity| activity.word(row.wait_reason.as_deref()).to_owned()),
        successor: row.successor.clone(),
    }
}

/// The wire's caps for the carrier a spawn holds, field for field: the `task` tool's `budget`
/// object and `frank lane spawn --budget` set the same six axes.
impl From<SpawnBudget> for LaneBudget {
    fn from(caps: SpawnBudget) -> Self {
        Self {
            max_requests: caps.requests,
            max_input_tokens: caps.input_tokens,
            max_output_tokens: caps.output_tokens,
            max_usd_micros: caps.usd_micros,
            max_wall_secs: caps.wall_secs,
            max_account_usage: caps.account_usage,
        }
    }
}

/// A replay key no other spawn call shares: the agent id, this process, the clock and a counter.
fn unique_spawn_key(agent: Option<&str>) -> String {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!(
        "{}-{}-{nanos}-{}",
        agent.unwrap_or_default(),
        std::process::id(),
        CALLS.fetch_add(1, Ordering::Relaxed)
    )
}

/// The spawn's refusal as a [`LaneSpawnError`]: the daemon's `record_too_large` refusal is the
/// bad-record failure, by the same decision the host and the client make; a `busy` refusal keeps its
/// wire word as a prefix, which the caller's retry reads; any other refusal keeps its message. A dead
/// link or no answer keeps its message as `Unknown`: the lane may have started. A spawn the daemon
/// can replay was sent twice before it comes here as `Unknown`.
fn spawn_failure(error: CallError) -> LaneSpawnError {
    match error {
        CallError::Refused { code, message } => match refusal_as_bad_record(code.clone(), &message) {
            Some(_) => LaneSpawnError::BadRecord(message),
            None if code == Some(ErrorCode::Busy) => {
                LaneSpawnError::Failed(format!("{}: {message}", ErrorCode::Busy.word()))
            }
            None => LaneSpawnError::Failed(message),
        },
        other => LaneSpawnError::Unknown(other.to_string()),
    }
}

impl LaneSpawner for LaneClient {
    fn spawn(&self, request: LaneSpawn) -> Result<SpawnedLane, LaneSpawnError> {
        let cwd = request
            .cwd
            .ok_or_else(|| LaneSpawnError::Failed("a lane needs a working directory".to_owned()))?;
        // A Machine target gets no key: the daemon already replays it by agent.
        // A resume gets none: the daemon never replays one.
        // A parentless review gets none: the daemon reads a key on it as the scheduler's.
        let keyless = request.machine.is_some()
            || request.resume.is_some()
            || (request.parent.is_none() && request.review_head.is_some());
        let key = (!keyless).then(|| unique_spawn_key(request.agent.as_deref()));
        let replayable = key.is_some()
            || (request.machine.is_some()
                && request.agent.as_deref().is_some_and(|agent| !agent.is_empty()));
        let target = match request.machine {
            Some(machine) => LaneTarget::Machine {
                machine,
                cwd,
                transcripts: request.transcripts,
            },
            None => LaneTarget::Local {
                cwd,
                transcripts: request.transcripts,
                resume: request.resume,
            },
        };
        let goal = (!request.verbatim).then(|| request.task.clone());
        let op = Op::SpawnLane(Box::new(SpawnLaneRequest {
            task: request.task,
            goal,
            role: request.role,
            parent: request.parent,
            starter: None,
            queued_at_ms: request.queued_at_ms,
            target,
            write: request.write,
            isolated: request.isolated,
            shared: request.shared,
            budget: request.budget.into(),
            label: Some(request.label).filter(|label| !label.is_empty()),
            agent: request.agent,
            key,
            concurrency: request.concurrency,
            profile: request.profile,
            thinking: request.thinking,
            approval_mode: request.approval_mode,
            experiment: None,
            arm: None,
            plan: None,
            trigger: Some(LaneTrigger::Person),
            priority: request.priority,
            chain: request.chain.clone(),
            model: request.model, model_grants: request.model_grants,
            role_routes: request.role_routes,
            delegable: request.delegable,
            width: request.width,
            width_cap: request.width_cap,
            reviewers: request.reviewers,
            context: request.context,
            delegation: request.delegation, gate_handoff: request.gate_handoff,
            result_check: request.result_check,
            approval_target: request.approval_target,
            tools: request.tools,
            revive: request.revive,
            review_head: request.review_head,
            report_to: request.report_to,
            hub_cwd: request.hub_cwd,
            trust: request.trust,
        }));
        let send = |op| {
            answered(
                &self.connector,
                op,
                Wait::Each(self.timeout),
                self.max_reply_bytes,
                self.root.clone(),
            )
        };
        // A lost reply leaves the lane unnamed: the same request again returns the lane the first
        // one started, or starts it if the first never arrived.
        let answer = if replayable {
            match send(op.clone()) {
                Err(CallError::Transport(_) | CallError::NoAnswer { .. }) => send(op),
                answer => answer,
            }
        } else {
            send(op)
        };
        match answer.map_err(spawn_failure)? {
            // `placed` is the one free text the task tool shows with the id, so the warnings ride on it.
            ServerMsg::LaneSpawned { lane, warnings, .. } => Ok(SpawnedLane {
                lane: lane.lane,
                placed: std::iter::once(lane.placed)
                    .chain(warnings)
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("; "),
            }),
            other => Err(LaneSpawnError::Unknown(format!(
                "unexpected spawn reply {other:?}"
            ))),
        }
    }

    fn follow<'a>(
        &'a self,
        lane: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<LaneReport, String>> + 'a>> {
        Box::pin(lane_client_follow::follow(self, lane))
    }

    fn progress(&self, lane: &str) -> Option<LaneProgress> {
        let row = self.lane_row(lane).ok()??;
        Some(progress_of(&row))
    }

    /// The roster is read once for all of `lanes`: one `lanes` request, not one per lane.
    fn progress_all(&self, lanes: &[&str]) -> Vec<Option<LaneProgress>> {
        let rows = match request(self, Op::Lanes(lanes::Lanes { lane: None, running_or_under: None })) {
            Ok(ServerMsg::Lanes { lanes: rows, .. }) => rows,
            _ => return vec![None; lanes.len()],
        };
        let by_id: std::collections::BTreeMap<&str, &LaneRow> = rows
            .iter()
            .filter(|row| row.kind == RowKind::Lane)
            .map(|row| (row.lane.as_str(), row))
            .collect();
        lanes
            .iter()
            .map(|lane| by_id.get(*lane).map(|row| progress_of(row)))
            .collect()
    }

    /// Every lane still running that carries a review head, from the same roster read
    /// `progress_all` makes: a launcher in another session counts these before spawning a
    /// second reviewer on the head.
    fn running_lanes(&self) -> Vec<RunningLane> {
        let rows = match request(self, Op::Lanes(lanes::Lanes { lane: None, running_or_under: None })) {
            Ok(ServerMsg::Lanes { lanes: rows, .. }) => rows,
            _ => return Vec::new(),
        };
        rows.into_iter()
            .filter(|row| {
                row.kind == RowKind::Lane
                    && row.state == LaneState::Running
                    && !row.review_head.is_empty()
            })
            .map(|row| RunningLane {
                lane: row.lane,
                seat: row.seat,
                model: row.model.unwrap_or_default(),
                review_head: row.review_head,
            })
            .collect()
    }

    /// Every running lane as `(lane id, label)`, no `review_head` filter; unlabelled is `""`.
    fn running_lane_labels(&self) -> Vec<(String, String)> {
        let rows = match request(self, Op::Lanes(lanes::Lanes { lane: None, running_or_under: None })) {
            Ok(ServerMsg::Lanes { lanes: rows, .. }) => rows,
            _ => return Vec::new(),
        };
        rows.into_iter()
            .filter(|row| row.kind == RowKind::Lane && row.state == LaneState::Running)
            .map(|row| (row.lane, row.label.unwrap_or_default()))
            .collect()
    }

    /// A cancel this machine's daemon does not answer is kept for its next start, and the user is
    /// told on stderr: the caller is often a process that is about to exit and cannot send it again.
    fn cancel(&self, lane: &str, session: Option<&str>) -> Result<(), String> {
        let send = || {
            let op = Op::LaneCancel(lane_cancel::LaneCancel {
                lane: lane.to_owned(),
                session: session.map(str::to_owned),
            });
            answered(
                &self.connector,
                op,
                Wait::Each(self.timeout),
                self.max_reply_bytes,
                self.root.clone(),
            )
        };
        let unanswered = match send() {
            Ok(_) => return Ok(()),
            Err(error @ CallError::Refused { .. }) => return Err(error.to_string()),
            Err(error) => error,
        };
        let Some(dir) = &self.owed_cancels else {
            return Err(unanswered.to_string());
        };
        // One file per asking process, so two clients cancelling one lane do not overwrite each other.
        let file = dir.join(format!("{lane}@{}.json", std::process::id()));
        let owed = OwedCancel {
            lane: lane.to_owned(),
            session: session.map(str::to_owned),
            asked_at: frank_types::now_ms() / 1000,
        };
        serde_json::to_vec(&owed)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| frank_fs::durable_write::durable_write_private(&file, &bytes))
            .map_err(|error| format!("{unanswered}; the cancel of {lane} could not be kept: {error:#}"))?;
        // The daemon may have started, and read the owed cancels, between the send and the write.
        let outcome = match send() {
            Ok(_) => Ok(()),
            Err(error @ CallError::Refused { .. }) => Err(error.to_string()),
            Err(_) => {
                let told = format!("lane {lane} will be cancelled at the next daemon start: {unanswered}");
                eprintln!("frank: {told}");
                return Err(told);
            }
        };
        // The daemon answered. A file it has already applied is gone; one left over is refused there.
        let _ = std::fs::remove_file(&file);
        outcome
    }

    fn send(&self, lane: &str, text: &str) -> Result<(), String> {
        request_at(
            self,
            Op::LaneSend(lane_send::LaneSend {
                lane: lane.to_owned(),
                text: text.to_owned(),
            }),
        )?;
        Ok(())
    }

    fn amend(&self, lane: &str, heading: &str, text: &str) -> Result<String, String> {
        request_at(
            self,
            Op::LaneAmend(lane_amend::LaneAmend {
                lane: lane.to_owned(),
                heading: heading.to_owned(),
                text: text.to_owned(),
            }),
        )?;
        Ok(format!("Amended {heading} of {lane}"))
    }
}

/// One request and its answer. The lane calls are not part of a session or a stream: a `lanes` or
/// `status` read may reuse an idle connection and is sent again on a fresh one if that one is dead,
/// and every other op dials its own, so a daemon restart wedges nothing.
fn request(client: &LaneClient, op: Op) -> Result<ServerMsg, String> {
    rooted_request(
        &client.connector,
        op,
        client.timeout,
        client.max_reply_bytes,
        client.root.clone(),
    )
    .map_err(|error| error.to_string())
}

fn request_at(client: &LaneClient, op: Op) -> Result<ServerMsg, String> {
    let response = request(client, op)?;
    if let ServerMsg::Error { message, .. } = &response {
        return Err(message.clone());
    }
    Ok(response)
}
/// Why a call to a daemon did not return its answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// The connection failed or closed before an answer: nothing is known about the call.
    Transport(String),
    /// The daemon did not answer within `limit`: its hello, or its answer to the call. `what` names which.
    NoAnswer { what: &'static str, limit: Duration },
    /// The daemon answered with a refusal.
    Refused {
        code: Option<crate::protocol::ErrorCode>,
        message: String,
    },
}

impl std::fmt::Display for CallError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) | Self::Refused { message, .. } => out.write_str(message),
            Self::NoAnswer { what, limit } => {
                write!(out, "the daemon sent no {what} within {limit:?}")
            }
        }
    }
}

/// One call to the daemon `connector` names, with the refusal kept apart from a dead link. A
/// caller that retries or marks a machine unreachable needs the difference. `timeout` bounds how
/// long the daemon may take to answer.
pub fn call_within(
    connector: &Connector,
    op: Op,
    timeout: Duration,
    max_reply_bytes: usize,
) -> Result<ServerMsg, CallError> {
    answered(connector, op, Wait::Each(timeout), max_reply_bytes, None)
}

/// One step of a probe whose calls share `deadline`: each call's hello and answer wait only for what
/// is left of it. `limit` is the setting the deadline came from, named in a refusal.
pub fn call_until(
    connector: &Connector,
    op: Op,
    deadline: std::time::Instant,
    limit: Duration,
    max_reply_bytes: usize,
) -> Result<ServerMsg, CallError> {
    answered(
        connector,
        op,
        Wait::Until { deadline, limit },
        max_reply_bytes,
        None,
    )
}

/// The one request of [`call_within`] and [`call_until`], with a refusal kept as `CallError::Refused`.
fn answered(
    connector: &Connector,
    op: Op,
    wait: Wait,
    max_reply_bytes: usize,
    root: Option<ClientRoot>,
) -> Result<ServerMsg, CallError> {
    let answer = exchange_blocking(
        connector.clone(),
        op,
        wait,
        Some(wait),
        max_reply_bytes,
        None,
        root,
    )?
    .ok_or_else(|| {
        CallError::Transport("the daemon closed the connection before answering".to_owned())
    })?;
    match answer {
        ServerMsg::Error { code, message, .. } => Err(CallError::Refused { code, message }),
        answer => Ok(answer),
    }
}

/// [`call_within`] for an op only a daemon that names `needs` takes: `None` when the daemon does not
/// name it, and the op was not sent.
pub fn call_within_if(
    connector: &Connector,
    op: Op,
    timeout: Duration,
    max_reply_bytes: usize,
    needs: &'static str,
) -> Result<Option<ServerMsg>, CallError> {
    match exchange_blocking(
        connector.clone(),
        op,
        Wait::Each(timeout),
        Some(Wait::Each(timeout)),
        max_reply_bytes,
        Some(needs),
        None,
    )? {
        None => Ok(None),
        Some(ServerMsg::Error { code, message, .. }) => Err(CallError::Refused { code, message }),
        Some(answer) => Ok(Some(answer)),
    }
}

pub(crate) fn request_within(
    connector: &Connector,
    op: Op,
    timeout: Duration,
    max_reply_bytes: usize,
) -> Result<ServerMsg, CallError> {
    rooted_request(connector, op, timeout, max_reply_bytes, None)
}

/// [`request_within`] for a client that may hold a foreign root: the root rides the hello.
fn rooted_request(
    connector: &Connector,
    op: Op,
    timeout: Duration,
    max_reply_bytes: usize,
    root: Option<ClientRoot>,
) -> Result<ServerMsg, CallError> {
    exchange_blocking(
        connector.clone(),
        op,
        Wait::Each(timeout),
        Some(Wait::Each(timeout)),
        max_reply_bytes,
        None,
        root,
    )?
    .ok_or_else(|| {
        CallError::Transport("the daemon closed the connection before answering".to_owned())
    })
}

/// A call the client itself refuses before sending: a refusal with no daemon error code.
fn refused(message: String) -> CallError {
    CallError::Refused {
        code: None,
        message,
    }
}

/// A client failure as a call's failure: the daemon's refusal keeps its code, and anything else
/// (a dead link, a record over the cap, a reply that is not the wire) is its message.
fn client_failure(error: ClientError) -> CallError {
    match error {
        ClientError::Daemon { code, message } => CallError::Refused { code, message },
        // A record over the cap, sent or received, is the wire's `record_too_large` refusal, not a
        // dead link: the send that failed never went out, and the peer is still answering.
        ClientError::Io(error) if is_bad_record(&error) => CallError::Refused {
            code: Some(ErrorCode::RecordTooLarge),
            message: error.to_string(),
        },
        other => CallError::Transport(other.to_string()),
    }
}

/// Whether the daemon behind `connector` answers a status call within `limit`: the liveness probe
/// of a forward. A refusal is an answer, since the link carried it; a link that closes or
/// stays silent (its hello or its answer is `NoAnswer`) is not.
pub(crate) async fn answers_within(
    connector: &Connector,
    limit: Duration,
    max_reply_bytes: usize,
) -> bool {
    !matches!(
        exchange(
            connector,
            Op::Status(Status {}),
            Wait::Each(limit),
            Some(Wait::Each(limit)),
            max_reply_bytes,
            None,
            None,
        )
        .await,
        Err(CallError::Transport(_) | CallError::NoAnswer { .. })
    )
}

