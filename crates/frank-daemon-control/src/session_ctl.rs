//! `frank daemon ps|send|steer|cancel`: the sessions one daemon holds, and the two ways to reach a
//! running turn. Every one of them starts the daemon when nothing answers and `daemon.autoStart` is on, so a `send` after a
//! reboot is still one command.
//!
//! Source: old Frank `crates/frank_cli/src/steer_cmd.rs` and `cancel_cmd.rs` for the two one-line
//! commands, and `daemon_cmd.rs` for the session listing and the send path. Reshaped onto the v2
//! wire, where a session is a descriptor the daemon owns rather than a file path. `daemon.autoStart`
//! off turns the start into an error that names `frank daemon start`.

use frank_settings::daemon::DaemonSettings;
use frank_settings::rpc::RpcSettings;
use frank_settings::session_search::SessionSearchSettings;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use frank_types::ApprovalMode;
use crate::daemon_out;
use anyhow::{Result, anyhow};
use frank_runtime::runtime::setup::Setup;
use frank_session::session::lane_report::{StoppedReplies, show_session_hint};
use frank_rpc::client::{ClientError, TcpClient, UnixClient};
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::entries::RpcCommand;
use frank_rpc::commands::refresh::Refresh;
use frank_rpc::commands::reload::{Reload, ReloadOutcome};
use frank_rpc::commands::stdio::set_plan::SetPlan;
use frank_rpc::daemon::{DaemonPaths, Limits, TokenFile};
use frank_rpc::jsonl::write_record;
use frank_panel_wire::{SessionPhase, SessionRowView};
use frank_rpc::protocol::{AskRow, ChatBuild, DaemonStatus, ServerMsg, SessionSnapshot};
use frank_types::{AgentEvent, AssistantMessage, Message, StopReason, ThinkingLevel};
use serde::Serialize;

use crate::daemon_spawn;
use crate::headless_resume;
use crate::send_no_wait::{self, SendReport};
pub use crate::session_close::close;
use tokio_util::sync::CancellationToken;

/// The daemon one of these commands speaks to, and the client that starts it.
pub struct Daemon {
    /// The setup these commands read the working directory, the model and the trust from.
    pub setup: Setup,
    paths: DaemonPaths,
    limits: Limits,
    timeout: Duration,
    poll: Duration,
    reload_wait: Duration,
    /// The `daemon.drainSecs` a reload's drain gives running turns to reach a model request before the daemon execs.
    drain_secs: u64,
    auto_start: bool,
    /// How long a run waits for the daemon to answer its socket when it reattaches to a turn.
    pub reattach_wait: Duration,
}

/// Resolve the daemon from the settings the global layer holds. Project settings may not move the
/// daemon, so this reads the global-only layer, the same one `frank daemon start` reads.
pub fn daemon(trust_override: Option<bool>) -> Result<Daemon> {
    daemon_in(trust_override, None)
}

/// The same daemon, with the setup read for `cwd` rather than the process directory, so `--cwd`
/// takes that project's settings for the model and profile a new session opens with.
fn daemon_in(trust_override: Option<bool>, cwd: Option<PathBuf>) -> Result<Daemon> {
    let setup = match cwd {
        Some(cwd) => Setup::load_in(cwd, trust_override)?,
        None => Setup::load(trust_override)?,
    };
    let settings = &setup.global_only.settings.get::<DaemonSettings>();
    let paths = DaemonPaths::resolve(&settings.dir, &setup.agent_dir)?;
    let limits = crate::limits::limits(&setup.global_only.settings, &setup.agent_dir);
    let timeout = Duration::from_millis(settings.start_timeout_ms);
    let poll = Duration::from_millis(settings.reload_poll_ms.max(1));
    let reload_wait = reload_wait(
        settings.drain_secs,
        settings.notify_timeout_secs,
        settings.reload_ready_secs,
        // The daemon's wait is bounded by its lane runtime's settings, the merged layer, so the term
        // comes from there and not from the global-only layer the rest of this handle reads.
        setup
            .loaded
            .settings
            .get::<SessionSearchSettings>()
            .archive_busy_timeout_ms,
    );
    let drain_secs = settings.drain_secs;
    let auto_start = settings.auto_start;
    let reattach_wait = settings.reattach_wait();
    Ok(Daemon {
        setup,
        paths,
        limits,
        timeout,
        poll,
        reload_wait,
        drain_secs,
        auto_start,
        reattach_wait,
    })
}

impl Daemon {
    /// The socket the daemon listens on, for a client that attaches without starting the daemon.
    pub fn socket(&self) -> std::path::PathBuf {
        self.paths.socket()
    }

    /// Refuses `action` from a binary that is not the installed one at the same build.
    pub fn ensure_installed(&self, action: &str) -> Result<()> {
        daemon_spawn::ensure_installed(action, &self.paths).map_err(|error| anyhow!(error))
    }

    /// Connect to the daemon, starting one when nothing answers on its socket and `daemon.autoStart`
    /// is on.
    pub async fn client(&self) -> Result<UnixClient> {
        let socket = self.paths.socket();
        match UnixClient::connect(&socket).await {
            Ok(client) => Ok(client),
            Err(ClientError::NotRunning) if !self.auto_start => Err(anyhow!(
                "daemon not running on {}; daemon.autoStart is off, so start one with `frank daemon start`",
                socket.display()
            )),
            Err(ClientError::NotRunning) => {
                daemon_spawn::start_for_client(&self.paths, &self.limits, self.timeout)
                    .await
                    .map_err(|error| anyhow!(error))?;
                UnixClient::connect(&socket)
                    .await
                    .map_err(|error| anyhow!("connect to daemon on {}: {error}", socket.display()))
            }
            Err(error) => Err(anyhow!("connect to daemon on {}: {error}", socket.display())),
        }
    }

    /// Connect to the TCP listener `endpoint` names (`tcp://IP:PORT`, the `--endpoint` form),
    /// presenting `FRANK_HOST_TOKEN` or the host token file. Unlike `client`, it never starts a
    /// daemon: the endpoint is another daemon's listener, so a refused connection is an error.
    pub async fn tcp_client(&self, endpoint: &str) -> Result<TcpClient> {
        let addr = endpoint.strip_prefix("tcp://").ok_or_else(|| {
            anyhow!("--endpoint {endpoint} is not supported: the endpoint must be tcp://IP:PORT")
        })?;
        let token = match std::env::var("FRANK_HOST_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
        {
            Some(token) => token,
            None => {
                let name = self
                    .setup
                    .global_only
                    .settings
                    .get::<DaemonSettings>()
                    .token_file
                    .clone();
                TokenFile::new(self.paths.dir(), &name)
                    .read()?
                    .unwrap_or_default()
            }
        };
        Ok(TcpClient::connect(addr).await?.host_token(token))
    }

    /// Starts the daemon when nothing answers and `daemon.autoStart` is on. A daemon that answers is
    /// used as it stands whatever build it runs; `frank daemon restart` replaces it. With `autoStart`
    /// off nothing starts; the caller finds out by connecting.
    pub async fn start_when_due(&self) -> Result<()> {
        let answering = daemon_spawn::probe(&self.paths.socket()).await;
        if self.auto_start && daemon_spawn::start_due(answering.as_ref()) {
            daemon_spawn::start_for_client(&self.paths, &self.limits, self.timeout)
                .await
                .map_err(|error| anyhow!(error))?;
        }
        Ok(())
    }
}

/// The stdout write result as a command result: a reader that closed the pipe is not an error.
pub fn wrote(result: io::Result<()>) -> Result<()> {
    daemon_out::settle(result).map_err(|error| anyhow!("write stdout: {error}"))
}

/// `frank daemon ps`: a header line, then one row per session the daemon holds. With `json`, one
/// JSON array of the session rows instead. With `endpoint` (`tcp://IP:PORT`), the sessions come from
/// the daemon's `daemon.listen` listener, through `Daemon::tcp_client`.
pub async fn ps(trust_override: Option<bool>, json: bool, endpoint: Option<&str>) -> Result<()> {
    let daemon = daemon(trust_override)?;
    let sessions = match endpoint {
        None => {
            let mut client = daemon.client().await?;
            client.sessions().await?
        }
        Some(endpoint) => daemon.tcp_client(endpoint).await?.sessions().await?,
    };
    let written = if json {
        json_line(&sessions)
    } else {
        print_sessions(&sessions)
    };
    wrote(written)
}

/// `frank daemon feed`: each `frank.panel/1` document the daemon publishes, as one compact JSON
/// line on stdout, until the daemon closes the connection or stdout closes.
pub async fn feed(trust_override: Option<bool>) -> Result<()> {
    let daemon = daemon(trust_override)?;
    let mut client = daemon.client().await?;
    client.subscribe().await?;
    while let Some(message) = client.next_msg().await? {
        if let ServerMsg::Feed { state } = message {
            let written = json_line(state.as_ref());
            if written.is_err() {
                return wrote(written);
            }
        }
    }
    Ok(())
}

fn print_sessions(sessions: &[SessionRowView]) -> io::Result<()> {
    daemon_out::line(format_args!(
        "{:<36}  {:<8}  {:<32}  {:<24}  {:<16}  cwd",
        "id", "state", "model", "title", "build"
    ))?;
    for session in sessions {
        daemon_out::line(format_args!(
            "{:<36}  {:<8}  {:<32}  {:<24}  {:<16}  {}",
            session.id,
            session.state.name(),
            session.model.as_deref().unwrap_or("-"),
            session.name.as_deref().unwrap_or("-"),
            session.build.as_deref().unwrap_or("-"),
            session.project
        ))?;
    }
    Ok(())
}

/// The launch and output options of `frank daemon send`, as the CLI parsed them.
#[derive(Debug, Default)]
pub struct SendOptions {
    /// `--session`: a session file path or a session id.
    pub session: Option<String>,
    /// `--continue`: the most recent session in the working directory.
    pub continue_session: bool,
    /// `--new`: a new session, whatever else is open.
    pub new: bool,
    pub model: Option<String>,
    pub thinking: Option<ThinkingLevel>,
    pub profile: Option<String>,
    pub name: Option<String>,
    pub approval_mode: Option<ApprovalMode>,
    /// `--cwd`: the project the session runs in. A relative path resolves against the process
    /// directory.
    pub cwd: Option<PathBuf>,
    /// `--plan`: plan mode on before the prompt.
    pub plan: bool,
    /// `--json`: the reply as one JSON object, as the last line.
    pub json: bool,
    /// `--stream`: every agent event as one JSON line before the reply.
    pub stream: bool,
    /// `--no-wait`: return once the prompt is queued, without waiting for the reply.
    pub no_wait: bool,
}

/// How a followed turn ended: the turn the daemon reports, which a reattach can change, and its error.
pub struct Ended {
    pub turn: String,
    pub error: Option<String>,
}

/// The chat's transcript text `send` prints: a message's line, and the text of a refusal.
pub trait Transcript {
    fn message_line(message: &Message) -> Option<(&'static str, String)>;
    fn refusal_text(reply: &AssistantMessage) -> String;
}

/// The held turn `send` follows when its connection is cut: the reattach, the follow and the cut test.
pub trait HeldTurn: Sized {
    fn connection_cut(error: &ClientError) -> bool;
    fn reattached(
        socket: &std::path::Path,
        session: &str,
        attach_max_bytes: usize,
        reattach_wait: Duration,
        subscriber_queue_depth: usize,
    ) -> impl Future<Output = Result<(Self, SessionSnapshot)>>;
    fn follow(
        &self,
        turn: &str,
        attached: Option<SessionSnapshot>,
        joined: bool,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> impl Future<Output = Result<Ended>>;
}

/// The reload log `reload` reads for the decision a forced reload wrote.
pub trait ReloadLog {
    fn last_reload_decision(log: &std::path::Path) -> Option<String>;
}

/// The installed `frank` build: its `--version` line, and the sha that line names.
pub trait InstalledVersion {
    fn probe_version(exe: &std::path::Path) -> Result<String, String>;
    fn version_sha(line: &str) -> Option<&str>;
}

/// `frank daemon send`: bind a session, run one turn on it, and print the reply once the turn has
/// ended. `--json` prints the reply as one object, and `--stream` prints each agent event as a line.
pub async fn send<T: Transcript, H: HeldTurn>(
    trust_override: Option<bool>,
    options: &SendOptions,
    text: &str,
) -> Result<()> {
    let cwd = options
        .cwd
        .as_ref()
        .map(|cwd| std::env::current_dir().map(|dir| dir.join(cwd)))
        .transpose()?;
    let daemon = daemon_in(trust_override, cwd)?;
    daemon.ensure_installed("send to the daemon")?;
    let mut client = daemon.client().await?.headless();
    let snapshot = client
        .open(headless_resume::open_request(&daemon.setup, trust_override, options), None)
        .await?;
    if options.plan {
        let command = serde_json::to_string(&RpcCommand::SetPlan(SetPlan { on: true }))?;
        let response = client.rpc(&command).await?;
        if !response.success {
            return Err(anyhow!(
                response.error.unwrap_or_else(|| "set_plan failed".to_owned())
            ));
        }
    }
    if options.no_wait {
        return send_no_wait::queue(&mut client, text, &snapshot.id, options.json).await;
    }
    let mut turn = None;
    let mut answer = None;
    let mut stopped = StoppedReplies::default();
    let mut reply_error = None;
    let mut stop = None;
    let mut stream_error = None;
    let mut on_event = |event: AgentEvent| {
        if options.stream
            && stream_error.is_none()
            && let Err(error) = write_record(&mut io::stdout(), &event)
        {
            stream_error = Some(error);
        }
        if let AgentEvent::MessageEnd { message } = &event {
            stopped.push(message);
            if let Some((_, text)) = T::message_line(message) {
                answer = Some(text);
            }
            if let Message::Assistant(reply) = message {
                stop = Some(reply.stop_reason);
                if reply.stop_reason == StopReason::Refusal && answer.as_deref().unwrap_or("").is_empty() {
                    answer = Some(T::refusal_text(reply));
                }
                reply_error = (reply.stop_reason == StopReason::Error).then(|| {
                    reply
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "the turn ended with an error".to_owned())
                });
            }
        }
    };
    let mut on_turn = |id: &str| turn = Some(id.to_owned());
    let turn_error = match client.prompt_observed(text, &mut on_event, &mut on_turn).await {
        Ok(turn_error) => turn_error,
        // A refusal the daemon sent, or an error before any turn was announced, is the run's error as it was.
        Err(error) if !H::connection_cut(&error) => return Err(error.into()),
        Err(error) => {
            // The connection closed under a turn the daemon announced, so the turn runs on: follow it to its end.
            let Some(running) = turn.clone() else {
                return Err(error.into());
            };
            let (held, attached) = H::reattached(
                &daemon.socket(),
                &snapshot.id,
                daemon.setup.loaded.settings.get::<RpcSettings>().attach_max_bytes,
                daemon.reattach_wait,
                daemon
                    .setup
                    .loaded
                    .settings
                    .get::<DaemonSettings>()
                    .subscriber_queue_depth,
            )
            .await?;
            let ended = held
                .follow(
                    &running,
                    Some(attached),
                    false,
                    &CancellationToken::new(),
                    &mut on_event,
                )
                .await?;
            turn = Some(ended.turn);
            ended.error
        }
    };
    let error = turn_error.or(reply_error);
    let read = show_session_hint(&snapshot.id);
    eprint!("{}", stopped.notice(answer.as_deref().unwrap_or(""), &read));
    let printed = if options.json {
        json_line(&SendReport {
            session: &snapshot.id,
            turn: turn.as_deref(),
            reply: answer.as_deref().unwrap_or(""),
            stop_reason: stop,
            error: error.as_deref(),
        })
    } else {
        match answer.as_deref() {
            Some(answer) if error.is_none() || !answer.is_empty() => daemon_out::line(answer),
            _ => Ok(()),
        }
    };
    if let Some(error) = error {
        // The turn error is the result; a failed write must not hide it.
        let _ = printed;
        return Err(anyhow!(error));
    }
    wrote(printed)?;
    match stream_error {
        Some(error) => wrote(Err(error)),
        None => Ok(()),
    }
}

/// One JSON value on its own line of stdout, with the same closed-pipe handling as the text lines.
pub fn json_line<T: Serialize + ?Sized>(value: &T) -> io::Result<()> {
    daemon_out::line(serde_json::to_string(value).map_err(io::Error::other)?)
}

/// `frank daemon refresh`: tell the attached chats of the targeted sessions to restart onto the
/// installed build, or with `check` only list the build each one runs. With neither `session` nor
/// `all`, every session is targeted. Each chat is one line, `<session>  <build or ->  behind|current`,
/// `current` when its build is the installed sha. The installed sha is omitted from the lines when
/// the installed `frank` cannot be probed.
pub async fn refresh<V: InstalledVersion + 'static>(
    trust_override: Option<bool>,
    session: Option<String>,
    all: bool,
    check: bool,
) -> Result<()> {
    let daemon = daemon(trust_override)?;
    let mut client = daemon.client().await?;
    let negotiated = client.hello().await?;
    if let Some(message) = frank_rpc::protocol::refresh_refusal(negotiated.minor, &negotiated.capabilities) {
        anyhow::bail!(message);
    }
    let installed = installed_sha::<V>().await;
    let chats = refresh_report(&mut client, session, all, check).await?;
    if chats.is_empty() {
        return wrote(daemon_out::line("no attached chats"));
    }
    wrote(write_chat_builds(&chats, installed.as_deref()))
}

/// Ask the daemon for its attached chats (`Op::Refresh`), with `check` nothing is restarted. The
/// caller has checked that the daemon names the refresh capability.
pub async fn refresh_report(
    client: &mut UnixClient,
    session: Option<String>,
    all: bool,
    check: bool,
) -> Result<Vec<ChatBuild>> {
    let all = all || session.is_none();
    match client.call(Op::Refresh(Refresh { session, all, check })).await? {
        ServerMsg::RefreshReport { chats, .. } => Ok(chats),
        other => Err(anyhow!("expected a refresh reply, got {other:?}")),
    }
}

/// One line per attached chat: `<session>  <build or ->  behind|current`, `current` when its build
/// is `installed`. Without an installed sha the state is left off. The session id and the build come
/// from the session file and the client, so they print escaped: a control byte in them shows as text.
pub fn write_chat_builds(chats: &[ChatBuild], installed: Option<&str>) -> io::Result<()> {
    chats.iter().try_for_each(|chat| {
        let build = chat.build.as_deref().unwrap_or("-");
        let session = chat.session.escape_default();
        let build = build.escape_default();
        match installed {
            Some(sha) => {
                let state = if chat.build.as_deref() == Some(sha) {
                    "current"
                } else {
                    "behind"
                };
                daemon_out::line(format_args!("{session}  {build}  {state}"))
            }
            None => daemon_out::line(format_args!("{session}  {build}")),
        }
    })
}

/// The estimate `frank daemon reload` waits on with a daemon that does not state its own budget: the
/// drain for running work (`daemon.drainSecs`), the notify the exec sends first
/// (`daemon.notifyTimeoutSecs`), the new image's readiness window (`daemon.reloadReadySecs`), and the
/// pre-exec wait for queued lane-fact writes (`sessionSearch.archiveBusyTimeoutMs`, in milliseconds).
/// A daemon that states its budget (`ReloadOutcome::Reloading::wait_ms`) decides the wait instead.
fn reload_wait(drain_secs: u64, notify_secs: u64, ready_secs: u64, archive_busy_ms: u64) -> Duration {
    Duration::from_secs(drain_secs.saturating_add(notify_secs).saturating_add(ready_secs))
        .saturating_add(Duration::from_millis(archive_busy_ms))
}

/// `frank daemon reload`: ask the running daemon to exec onto the installed build at the same pid.
/// `already up to date` when the sha matches, unless `force`. Otherwise the daemon drains and execs.
/// With running turns this returns at once after the report, so a cancel or refusal later goes to
/// `daemon.log` only, and the exec follows once each turn stops at its next model request (one that has not by
/// `daemon.drainSecs` is handed over as it is). With none,
/// the connection closes with the exec, and then this polls the status every `daemon.reloadPollMs`
/// until the new build answers. A cancel or a refusal arrives on the connection as an error. A close
/// before the report is the exec too, when the daemon execs before it reads this request: then this
/// waits for the build a plain reload asked for (`daemon.reloadPollMs` apart, up to the client's own
/// estimate of the exec), and fails with the close when that build does not answer in time.
pub async fn reload<U: ReloadLog>(
    trust_override: Option<bool>,
    force: bool,
    installed: bool,
    caller: Option<String>,
) -> Result<()> {
    let daemon = daemon(trust_override)?;
    if let Some(line) = crate::daemon_spawn::scratch_refusal(
        std::env::var_os(crate::daemon_spawn::SCRATCH_ENV).as_deref(),
        daemon.paths.dir(),
    ) {
        anyhow::bail!("{line}");
    }
    // Capture the caller's chain before the request, as a stop row does, so the daemon can
    // name who asked in its restart row and logs. A caller the client already has (the CLI's
    // session or pid) is kept and the chain appended; a restart passes none and gets the chain.
    let caller = Some(match caller {
        Some(caller) => format!("{caller}; {}", daemon_spawn::caller_chain()),
        None => daemon_spawn::caller_chain(),
    });
    // The build a plain reload asks for is this command's own build. `installed` asks for the installed
    // build, which this function does not read, so a close on that path stays an error.
    let wanted = (!installed).then(|| {
        let sha = frank_types::build_id().sha;
        sha.strip_suffix("-dirty").unwrap_or(sha).to_owned()
    });
    let mut client = daemon.client().await?;
    let socket = daemon.socket();
    let (id, outcome) = match request_reload(&mut client, &socket, force, installed, caller).await {
        Ok(reply) => reply,
        Err(closed) => match wanted {
            Some(to) if is_closed_unanswered(&closed) => {
                return await_exec(&daemon, &to, closed).await;
            }
            _ => return Err(closed),
        },
    };
    match outcome {
        ReloadOutcome::UpToDate { build } => wrote(daemon_out::line(format_args!(
            "already up to date: build {build}"
        ))),
        ReloadOutcome::Reloading {
            from,
            to,
            turns,
            wait_ms,
        } => {
            if force {
                print_forced::<U>(&daemon.paths.log())?;
            }
            wrote(daemon_out::line(format_args!(
                "reloading daemon onto build {to} (was {from})"
            )))?;
            if turns > 0 {
                return wrote(daemon_out::line(format_args!(
                    "{turns} running turn(s) stop at their next model request and the new build continues them; one still inside a tool call or model reply after {drain}s (daemon.drainSecs) is handed over as it is. A refused reload lets them go on; a stop or a failed handover cancels it (daemon.log says which). frank daemon status shows build {to} once it answers.",
                    drain = daemon.drain_secs,
                )));
            }
            let budget = if wait_ms > 0 {
                Duration::from_millis(wait_ms)
            } else {
                daemon.reload_wait
            };
            let deadline = Instant::now() + budget;
            // The old image closes this connection as it execs, so the close is the exec. Until then a
            // message with this request's id is the reload's cancel or refusal, and it ends the wait.
            loop {
                match tokio::time::timeout_at(deadline.into(), client.next_msg()).await {
                    // The old image still holds the connection: no exec happened, so no status may
                    // count (a `--force` onto the same build would match the old image's sha).
                    Err(_) => anyhow::bail!(
                        "the daemon did not exec onto build {to} within {} ms (the daemon's own wait budget: drain, exec notice, readiness window and lane-fact write wait)",
                        budget.as_millis()
                    ),
                    Ok(Ok(Some(ServerMsg::Error {
                        id: Some(reply),
                        code,
                        message,
                    }))) if reply == id => {
                        return Err(ClientError::Daemon { code, message }.into());
                    }
                    Ok(Ok(Some(_))) => {}
                    // EOF is the exec: the old image's fds close with it. A read error is not an exec.
                    Ok(Ok(None)) => break,
                    Ok(Err(error)) => return Err(error.into()),
                }
            }
            // Only a status from the new image counts: the old one has closed its socket before the
            // exec. A `--force` reload onto the same build is told apart by that close, not by the sha.
            match await_build(&daemon, &to, deadline).await {
                Ok(status) => wrote(daemon_out::line(format_args!(
                    "daemon pid {} now runs build {to}",
                    status.pid
                ))),
                Err(_) => anyhow::bail!(
                    "the daemon did not answer on build {to} within {} ms (the daemon's own wait budget: drain, exec notice, readiness window and lane-fact write wait)",
                    budget.as_millis()
                ),
            }
        }
    }
}

/// The hello, and the refusal of a daemon that predates the `reload` op.
async fn ensure_reload(client: &mut UnixClient, socket: &std::path::Path, installed: bool) -> Result<()> {
    let negotiated = client.hello().await?;
    let installed_exec = !installed || negotiated.minor >= 46;
    if !negotiated.capabilities.has(frank_rpc::protocol::RELOAD) || !installed_exec {
        let build = daemon_spawn::probe(socket)
            .await
            .map_or_else(|| "unknown".to_owned(), |status| status.build);
        anyhow::bail!(
            "the daemon on build {build} (protocol minor {}) cannot reload{}; restart it with this build",
            negotiated.minor,
            if installed_exec {
                ""
            } else {
                " onto the installed build"
            }
        );
    }
    Ok(())
}

/// Sends the reload request and reads the report that answers it: the request's id, and the outcome.
async fn request_reload(
    client: &mut UnixClient,
    socket: &std::path::Path,
    force: bool,
    installed: bool,
    caller: Option<String>,
) -> Result<(u64, ReloadOutcome)> {
    ensure_reload(client, socket, installed).await?;
    let id = client
        .send(Op::Reload(Reload {
            force,
            installed,
            caller,
        }))
        .await?;
    let outcome = report(client, id).await?;
    Ok((id, outcome))
}

/// True when `error` is a connection that went away under a request unanswered. A daemon that execs
/// before it reads a request leaves the connection closed: the client reads an end of stream
/// (`UnexpectedEof`), or a reset when the request was still unread in the socket (`ConnectionReset`),
/// and a write after the close is a `BrokenPipe`. Each reaches here as `ClientError::Io`, through
/// `From<io::Error>` in `frank-rpc`'s client.rs, so the kind is tested on that typed error.
fn is_closed_unanswered(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Io(io_error))
            if matches!(
                io_error.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
            )
    )
}

/// A plain reload whose connection closed before the report: the daemon exec'd first. Waits
/// `daemon.reload_wait` for `to`, the build the reload asked for. Prints the same line as a reload
/// that reports, or fails with `closed` and the build that does answer.
async fn await_exec(daemon: &Daemon, to: &str, closed: anyhow::Error) -> Result<()> {
    let budget = daemon.reload_wait;
    match await_build(daemon, to, Instant::now() + budget).await {
        Ok(status) => wrote(daemon_out::line(format_args!(
            "daemon pid {} now runs build {to}",
            status.pid
        ))),
        Err(Some(status)) => Err(anyhow!(
            "{closed}; the daemon answers on build {} (pid {}), not on build {to} within {} ms",
            status.build,
            status.pid,
            budget.as_millis()
        )),
        Err(None) => Err(anyhow!(
            "{closed}; nothing answers on build {to} within {} ms",
            budget.as_millis()
        )),
    }
}

/// Polls the daemon's status every `daemon.poll` until it answers on build `to`, or `deadline`
/// passes. `Ok` is the status that answered on `to`. `Err` is the last status that answered on another
/// build, or `None` when nothing answered.
async fn await_build(
    daemon: &Daemon,
    to: &str,
    deadline: Instant,
) -> Result<DaemonStatus, Option<DaemonStatus>> {
    let socket = daemon.socket();
    let mut last = None;
    loop {
        if let Some(status) = daemon_spawn::probe(&socket).await {
            if status.build.strip_suffix("-dirty").unwrap_or(&status.build) == to {
                return Ok(status);
            }
            last = Some(status);
        }
        if Instant::now() >= deadline {
            return Err(last);
        }
        tokio::time::sleep(daemon.poll).await;
    }
}

/// The report that answers request `id`. A reloading push can arrive before it; only the report, or an
/// error with the request's id, answers the request. A close before it is an `UnexpectedEof` error:
/// the exec, when the daemon execs before it answers.
async fn report(client: &mut UnixClient, id: u64) -> Result<ReloadOutcome> {
    loop {
        match client.next_msg().await? {
            Some(ServerMsg::ReloadReport { id: reply, outcome }) if reply == id => {
                return Ok(outcome);
            }
            Some(ServerMsg::Error {
                id: Some(reply),
                code,
                message,
            }) if reply == id => return Err(ClientError::Daemon { code, message }.into()),
            Some(_) => {}
            None => {
                return Err(ClientError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the daemon closed the connection before answering",
                ))
                .into());
            }
        }
    }
}

/// The line the daemon wrote for a forced reload, which refused its settings check and went ahead. The
/// daemon writes it before its reply, so the reader finds it at the end of daemon.log.
fn print_forced<U: ReloadLog>(log: &std::path::Path) -> Result<()> {
    match U::last_reload_decision(log).filter(|line| line.contains("reload forced")) {
        Some(line) => wrote(daemon_out::line(format_args!("{line}"))),
        None => Ok(()),
    }
}

/// The sha of the installed `frank`, from its `--version` line on a blocking thread; `None` when
/// the binary cannot be probed.
pub async fn installed_sha<V: InstalledVersion + 'static>() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let line = tokio::task::spawn_blocking(move || V::probe_version(&exe))
        .await
        .ok()?
        .ok()?;
    V::version_sha(&line).map(str::to_owned)
}

/// `frank daemon steer`: queue text onto the running turn of one session.
pub async fn steer(trust_override: Option<bool>, session: &str, text: &str) -> Result<()> {
    let daemon = daemon(trust_override)?;
    daemon.ensure_installed("steer the daemon")?;
    let mut client = daemon.client().await?;
    client.steer(Some(session), text).await?;
    wrote(daemon_out::line(format_args!("steered {session}")))
}

/// `frank daemon cancel`: end the running turn of one session as aborted. A session with no turn in
/// flight is refused, as `steer` refuses it, rather than reported as cancelled.
pub async fn cancel(trust_override: Option<bool>, session: &str) -> Result<()> {
    let daemon = daemon(trust_override)?;
    daemon.ensure_installed("cancel on the daemon")?;
    let mut client = daemon.client().await?;
    let rows = client.sessions().await?;
    match turn_of(&rows, session) {
        Turn::Idle => Err(anyhow!("no turn is running")),
        Turn::Ambiguous => Err(anyhow!(
            "more than one session titled {session} holds a turn; cancel it by id"
        )),
        Turn::Held(id) => {
            client.cancel(Some(id)).await?;
            wrote(daemon_out::line(format_args!("cancelled {session}")))
        }
        Turn::Unknown => {
            client.cancel(Some(session)).await?;
            wrote(daemon_out::line(format_args!("cancelled {session}")))
        }
    }
}

/// What `cancel` finds for a name: the id of the session holding a turn, no turn in the sessions the
/// name addresses, or no session the name addresses (the daemon answers that).
enum Turn<'a> {
    Held(&'a str),
    /// Several sessions share the title and hold a turn, so no one of them is the name's.
    Ambiguous,
    Idle,
    Unknown,
}

/// Which session `name` addresses holds a turn. A name that picks one row is checked on that row. A
/// title shared by several rows is cancelled on the one row that holds a turn, by its id, so the
/// daemon's own pick among the shared title never decides; it is idle only when none of them holds a
/// turn, and ambiguous when more than one does.
fn turn_of<'a>(rows: &'a [SessionRowView], name: &str) -> Turn<'a> {
    if let Some(row) = named_row(rows, name) {
        return if holds_turn(row.state) {
            Turn::Held(&row.id)
        } else {
            Turn::Idle
        };
    }
    let mut titled = rows
        .iter()
        .filter(|row| row.name.as_deref() == Some(name))
        .peekable();
    if titled.peek().is_none() {
        return Turn::Unknown;
    }
    let mut holders = titled.filter(|row| holds_turn(row.state));
    match (holders.next(), holders.next()) {
        (Some(row), None) => Turn::Held(&row.id),
        (Some(_), Some(_)) => Turn::Ambiguous,
        _ => Turn::Idle,
    }
}

/// Whether a session phase holds a turn: the phases `SessionEntry::state` reports while a turn
/// holds the session.
fn holds_turn(phase: SessionPhase) -> bool {
    matches!(
        phase,
        SessionPhase::Running
            | SessionPhase::Queued
            | SessionPhase::AwaitingApproval
            | SessionPhase::WaitingOnAsk
    )
}

/// The row `Registry::resolve` picks for `name`: the exact id, else the one id it prefixes, else the
/// one row with that title. `None` when no row matches, or when more than one row shares the title
/// (`turn_of` then picks among those by the turn they hold), and the daemon then answers.
pub(crate) fn named_row<'a>(rows: &'a [SessionRowView], name: &str) -> Option<&'a SessionRowView> {
    if let Some(row) = rows.iter().find(|row| row.id == name) {
        return Some(row);
    }
    let mut prefixed = rows.iter().filter(|row| row.id.starts_with(name));
    if let Some(first) = prefixed.next()
        && prefixed.next().is_none()
    {
        return Some(first);
    }
    let mut titled = rows.iter().filter(|row| row.name.as_deref() == Some(name));
    let first = titled.next()?;
    titled.next().is_none().then_some(first)
}

/// `frank daemon asks`: the asks waiting for an answer in `session`, else in every session.
pub async fn asks(trust_override: Option<bool>, session: Option<&str>, json: bool) -> Result<()> {
    let daemon = daemon(trust_override)?;
    let mut client = daemon.client().await?;
    let asks = client.asks(session).await?;
    let written = if json { json_line(&asks) } else { print_asks(&asks) };
    wrote(written)
}

fn print_asks(asks: &[AskRow]) -> io::Result<()> {
    for row in asks {
        for question in &row.questions {
            daemon_out::line(format_args!(
                "{} ask {}: {}",
                row.session, row.ask, question.question
            ))?;
            for (index, option) in question.options.iter().enumerate() {
                daemon_out::line(format_args!("  {}. {}", index + 1, option.label))?;
            }
            if !row.other_label.is_empty() {
                daemon_out::line(format_args!("  {}", row.other_label))?;
            }
        }
    }
    Ok(())
}

/// `frank daemon answer`: answer the ask numbered `ask` with `answers`, a JSON array holding one
/// `{"selected": [...], "custom": null}` per question.
pub async fn answer(trust_override: Option<bool>, ask: u64, session: Option<&str>, answers: &str) -> Result<()> {
    let answers = serde_json::from_str(answers)
        .map_err(|error| anyhow!("--answers is not a JSON array of answers: {error}"))?;
    let daemon = daemon(trust_override)?;
    let mut client = daemon.client().await?;
    client.answer(ask, session, answers).await?;
    wrote(daemon_out::line(format_args!("answered {ask}")))
}
