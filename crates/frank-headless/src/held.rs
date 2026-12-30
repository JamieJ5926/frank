//! A run's session on the daemon. The run is a client of the daemon, so the daemon stays the one
//! writer to the session file. A run for a new session opens it there, so it shows in `daemon ps`
//! and the panel and answers to `--session <title>`. A run that names a held session attaches to
//! it, and so does a `-c` or `--session FILE` run whose transcript another process is writing. A
//! run that names none and cannot be carried over the wire keeps the local path.

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use frank_rpc::client::ClientError;
use frank_rpc::commands::stdio::prompt::Prompt;
use frank_rpc::commands::{
    self,
    entries::{Op, RpcCommand},
};
use frank_rpc::host::{Broadcast, Host};
use frank_rpc::protocol::{
    CHECK_COMMANDS, Capabilities, PROTOCOL_MINOR, PROTOCOL_VERSION, ServerMsg, SessionSnapshot,
    Target, window_budget,
};
use frank_rpc::port::CompactionFailed;
use frank_runtime::overrides::RunOverrides;
use frank_runtime::runtime::SessionFlags;
use frank_runtime::runtime::setup::{Setup, names_session_file, session_dir};
use frank_session::session::{SessionManager, store_caps::lease_held_elsewhere};
use frank_types::{AgentEvent, Message};
use tokio_util::sync::CancellationToken;

use crate::daemon_port::DaemonPort;

/// How often a reattach redials a daemon that does not answer yet, and the pause before each redial.
pub const REATTACH_POLL: Duration = Duration::from_millis(100);
/// Closes in a row, with nothing sent in between, that end a reattaching run. A daemon that accepts a
/// connection and drops it again would otherwise be dialed forever.
const MAX_SILENT_CLOSES: u32 = 5;

/// The error a turn reports when the daemon dropped the events that would have ended it: its
/// `TurnEnded` may have carried a failure, so success is not confirmed.
const UNKNOWN_OUTCOME: &str = "the turn ended while the daemon dropped events for this run, so its outcome could not be confirmed";

/// How a followed turn ended: the turn the daemon reports, which a reattach can change, and its error.
pub struct Ended {
    pub turn: String,
    pub error: Option<String>,
}

/// A session the daemon holds, attached for one run.
pub struct Held {
    host: Rc<Host>,
    /// The socket the run dialed, which a reattach dials again.
    socket: PathBuf,
    /// The daemon's id for the session, which a reattach attaches to.
    session: String,
    /// How long a reattach waits for the daemon to answer its socket.
    reattach_wait: Duration,
    /// The attach window's byte budget the run asks for, `rpc.attachMaxBytes`.
    attach_max_bytes: usize,
    /// The session's header as the daemon's attach reply carries it, the first line of its file.
    header: Option<serde_json::Value>,
    /// Whether the daemon names `check_commands`, so a held run asks it about every message first.
    check_commands: bool,
    /// The turn this run was following when it began a reattach it has not finished; while set, the
    /// connection may carry no attached session.
    unattached: RefCell<Option<String>>,
}

/// What the daemon holds under a `--session NAME`.
enum Named {
    /// The one held session the name addresses.
    Id(String),
    /// No held session answers to the name.
    Unheld,
    /// A title two or more held sessions share, with their ids in order.
    SharedTitle(Vec<String>),
}

/// The daemon's session for `--session NAME`, given each held session's id and title. The rule is
/// the registry's: an exact id, then a unique id prefix, then a title. An ambiguous prefix falls
/// through to the title rule, as it does there, and a title several sessions share addresses none
/// of them.
fn held_id<'a>(
    sessions: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    name: &str,
) -> Named {
    let sessions: Vec<(&str, Option<&str>)> = sessions.into_iter().collect();
    if let Some((id, _)) = sessions.iter().find(|(id, _)| *id == name) {
        return Named::Id((*id).to_owned());
    }
    let prefixed: Vec<&str> = sessions
        .iter()
        .filter(|(id, _)| id.starts_with(name))
        .map(|(id, _)| *id)
        .collect();
    if let [only] = prefixed.as_slice() {
        return Named::Id((*only).to_owned());
    }
    let mut titled: Vec<&str> = sessions
        .iter()
        .filter(|(_, title)| *title == Some(name))
        .map(|(id, _)| *id)
        .collect();
    match titled.as_mut_slice() {
        [] => Named::Unheld,
        [only] => Named::Id((*only).to_owned()),
        shared => {
            shared.sort_unstable();
            Named::SharedTitle(shared.iter().map(|id| (*id).to_owned()).collect())
        }
    }
}

/// Why a run keeps its session in its own process. Decided once from the flags, before the daemon
/// is asked anything.
#[derive(Debug, PartialEq, Eq)]
enum InProcess {
    /// `--no-session`: nothing is saved, so there is nothing for a daemon to hold.
    NoSession,
    /// `--fork`: the copy is made in this process.
    Fork,
    /// `--account` picks a credential the open request cannot carry.
    Account,
    /// An override the open request cannot carry: tools, prompts, plan, api key and the like.
    Overrides,
}

/// What a run asks of the daemon.
#[derive(Debug, PartialEq, Eq)]
enum Claim<'a> {
    Local(InProcess),
    /// `--session NAME`: attach when the daemon holds it, else run in process.
    Named(&'a str),
    /// A saved session found by its file: attach when another process is writing the file and the
    /// daemon holds the session, else run in process.
    Saved(Saved<'a>),
    /// A new session the daemon opens and holds.
    New,
}

/// How a run finds the file of the saved session it resumes.
#[derive(Debug, PartialEq, Eq)]
enum Saved<'a> {
    /// `-c`: the newest root session in the session directory.
    Newest,
    /// `--session FILE`.
    File(&'a str),
}

fn claim<'a>(flags: &SessionFlags<'a>, account: Option<&str>) -> Claim<'a> {
    if flags.no_session {
        return Claim::Local(InProcess::NoSession);
    }
    if flags.fork.is_some() {
        return Claim::Local(InProcess::Fork);
    }
    if let Some(name) = flags.session {
        return if names_session_file(name) {
            Claim::Saved(Saved::File(name))
        } else {
            Claim::Named(name)
        };
    }
    if flags.continue_session {
        return Claim::Saved(Saved::Newest);
    }
    if account.is_some() {
        return Claim::Local(InProcess::Account);
    }
    let carried = RunOverrides {
        thinking: None,
        approval_mode: None,
        profile: None,
        // `print` is not carried: an open request cannot carry it, so a new print run stays
        // in process rather than becoming a second root chat on the daemon.
        print: flags.overrides.print,
        enabled_models: None,
        no_context_files: false,
        no_skills: false,
        no_prompt_templates: false,
        no_themes: false,
        no_extensions: false,
        no_mcp: false,
        offline: false,
        ..flags.overrides.clone()
    };
    if carried != RunOverrides::default() {
        return Claim::Local(InProcess::Overrides);
    }
    Claim::New
}

/// The id of the session a `-c` or `--session FILE` run resumes, when another process holds the
/// write lease on its file. Only then can the run not open the file itself, so `None` keeps it in
/// process.
fn leased_session(
    saved: Saved<'_>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
) -> Result<Option<String>> {
    let cwd = std::env::current_dir()?;
    let file = match saved {
        Saved::File(name) => Some(frank_fs::path_utils::resolve_to_cwd(name, &cwd)?),
        Saved::Newest => {
            let setup = Setup::load_quiet_in(cwd, trust_override)?;
            let dirs = session_dir(
                flags.session_dir,
                &setup.app.session_dir_env,
                std::env::var(&setup.app.session_dir_env).ok().as_deref(),
                setup.loaded.settings.session_dir.as_deref(),
                &setup.cwd,
                &setup.agent_dir.join(&setup.app.sessions_dir_name),
            )?;
            SessionManager::continue_target(&dirs.dir)
        }
    };
    let Some(file) = file.filter(|file| lease_held_elsewhere(file)) else {
        return Ok(None);
    };
    Ok(Some(
        SessionManager::open_read_only(&file)?.header().id.clone(),
    ))
}

/// The profile a session this run opens on the daemon runs: `--profile` or `FRANK_PROFILE` when one
/// names it, else the daemon's `activeProfile` (the `None` this returns). A text print run never
/// opens here: `connect` returns `None` for one before any open, so no `printProfile` fallback
/// is wired on this path.
fn open_profile(flags: &SessionFlags<'_>, _trust_override: Option<bool>) -> Result<Option<String>> {
    Ok(flags
        .overrides
        .profile
        .clone()
        .or_else(frank_settings::profile_override))
}

/// Opens the session the run belongs to on the daemon, or returns `None` when the run should open
/// the session itself. A run that names a session attaches to the daemon's copy when it holds one.
/// A run for a new session starts the daemon when `daemon.autoStart` is on and opens the session
/// there, so it shows in `daemon ps` and answers to `--session <title>`. A daemon that refuses the
/// handshake is an error, not a `None`: falling back to the local path would write a session file
/// the daemon may be writing.
pub async fn connect(
    model: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    daemon: &dyn DaemonPort,
) -> Result<Option<Held>> {
    let attached = connect_at(model, account, trust_override, flags, daemon, Target::New).await?;
    Ok(attached.map(|(held, _)| held))
}

/// [`connect`] that gives up when `cancel` fires. An attach can wait as long as a command holds the
/// chat, so a signal has to end the wait. Dropping the future drops the [`Host`], which closes the
/// connection, so the daemon binds nothing and no message is sent.
pub async fn connect_until(
    cancel: &CancellationToken,
    model: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    daemon: &dyn DaemonPort,
) -> Result<Option<Held>> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => bail!("the run was cancelled while it waited to attach"),
        held = connect(model, account, trust_override, flags, daemon) => held,
    }
}

/// [`connect`] with the session an open request names: `target` is what the daemon opens when the
/// run names no held session. Answers the attach reply's snapshot with the session.
async fn connect_at(
    model: Option<&str>,
    account: Option<&str>,
    trust_override: Option<bool>,
    flags: &SessionFlags<'_>,
    daemon: &dyn DaemonPort,
    target: Target,
) -> Result<Option<(Held, SessionSnapshot)>> {
    let named = match claim(flags, account) {
        Claim::Local(_) => return Ok(None),
        Claim::Named(name) => Some(name.to_owned()),
        Claim::Saved(saved) => match &target {
            // A reconnect rejoins the session the run attached to, whoever writes its file now.
            Target::Id { id } => Some(id.clone()),
            _ => match leased_session(saved, trust_override, flags)? {
                Some(id) => Some(id),
                None => return Ok(None),
            },
        },
        Claim::New => None,
    };
    // A print run never opens a session on the daemon: an open request cannot carry
    // `print`, so an opened claim could never tell the run was ephemeral. A print run naming
    // a held session attaches instead, under the daemon's own lease.
    if flags.overrides.print && named.is_none() {
        return Ok(None);
    }
    let link = daemon.link(trust_override, named.is_none()).await?;
    let socket = link.socket;
    let host = match Host::connect(&socket, link.subscriber_queue_depth).await {
        Ok(host) => host,
        Err(ClientError::NotRunning) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let capabilities = hello(&host).await?;
    let attach_max_bytes = link.attach_max_bytes;
    let op = match named {
        Some(name) => {
            let sessions = match answered(
                host.call(Op::Sessions(commands::sessions::Sessions {}))
                    .await?,
            )? {
                ServerMsg::Sessions { sessions, .. } => sessions,
                other => bail!("expected a sessions reply, got {other:?}"),
            };
            let held = sessions
                .iter()
                .map(|session| (session.id.as_str(), session.name.as_deref()));
            let id = match held_id(held, &name) {
                Named::Id(id) => id,
                Named::Unheld => return Ok(None),
                Named::SharedTitle(ids) => bail!(
                    "more than one session titled {name}: {}; name it by id",
                    ids.join(", ")
                ),
            };
            refuse_per_run_options(model, account, flags)?;
            Op::Attach(commands::attach::Attach {
                session: id,
                interactive: false,
                print: flags.overrides.print,
                build: None,
                max_bytes: window_budget(&capabilities, attach_max_bytes),
            })
        }
        None => Op::Open(commands::open::OpenRequest {
            cwd: std::env::current_dir()?,
            target,
            session_dir: flags.session_dir.map(Path::to_path_buf),
            session_id: flags.session_id.map(str::to_owned),
            no_session: false,
            model: model.map(str::to_owned),
            trust: trust_override,
            thinking: flags.overrides.thinking,
            approval_mode: flags.overrides.approval_mode,
            name: flags.name.map(str::to_owned),
            profile: open_profile(flags, trust_override)?,
            interactive: false,
            enabled_models: flags.overrides.enabled_models.clone(),
            no_context_files: flags.overrides.no_context_files,
            no_skills: flags.overrides.no_skills,
            no_prompt_templates: flags.overrides.no_prompt_templates,
            no_themes: flags.overrides.no_themes,
            no_extensions: flags.overrides.no_extensions,
            no_mcp: flags.overrides.no_mcp,
            offline: flags.overrides.offline,
            mcp_servers: Vec::new(),
            build: None,
            max_bytes: window_budget(&capabilities, attach_max_bytes),
        }),
    };
    match answered(host.call(op).await?)? {
        ServerMsg::Attached {
            session, header, ..
        } => {
            let held = Held {
                host: Rc::new(host),
                socket,
                session: session.id.clone(),
                reattach_wait: link.reattach_wait,
                attach_max_bytes,
                header,
                check_commands: capabilities.has(CHECK_COMMANDS),
                unattached: RefCell::new(None),
            };
            Ok(Some((held, *session)))
        }
        other => bail!("expected an attached reply, got {other:?}"),
    }
}

/// The Hello handshake every connection to the daemon opens with, for a run that speaks headless.
/// Answers the daemon's capabilities.
async fn hello(host: &Host) -> Result<Capabilities, ClientError> {
    match host
        .call(Op::Hello(commands::hello::Hello {
            protocol: PROTOCOL_VERSION,
            minor: PROTOCOL_MINOR,
            machine: None,
            token: None,
            headless: true,
            observer: false,
            client_root: None,
        }))
        .await?
    {
        ServerMsg::Hello { capabilities, .. } => Ok(capabilities),
        ServerMsg::Error { message, code, .. } => Err(ClientError::Daemon { code, message }),
        other => Err(ClientError::Protocol(format!(
            "daemon handshake failed: {other:?}"
        ))),
    }
}

/// Hello, then attach to `session`: what a rejoined connection needs before it carries a turn.
/// Answers the snapshot with the session's header the attach reply carries.
async fn hello_and_attach(
    host: &Host,
    session: &str,
    attach_max_bytes: usize,
) -> Result<(SessionSnapshot, Option<serde_json::Value>, bool), ClientError> {
    let capabilities = hello(host).await?;
    match host
        .call(Op::Attach(commands::attach::Attach {
            session: session.to_owned(),
            interactive: false,
            print: false,
            build: None,
            max_bytes: window_budget(&capabilities, attach_max_bytes),
        }))
        .await?
    {
        ServerMsg::Attached {
            session: snapshot,
            header,
            ..
        } => Ok((*snapshot, header, capabilities.has(CHECK_COMMANDS))),
        ServerMsg::Error { message, code, .. } => Err(ClientError::Daemon { code, message }),
        other => Err(ClientError::Protocol(format!(
            "expected an attached reply, got {other:?}"
        ))),
    }
}

/// True for a connection the daemon closed or never answered, not for a refusal it sent.
pub fn connection_cut(error: &ClientError) -> bool {
    match error {
        ClientError::NotRunning | ClientError::Closed => true,
        ClientError::Io(error) => !frank_rpc::is_bad_record(error),
        _ => false,
    }
}

/// The one retry loop. An attempt whose error `retry` accepts is tried again after a poll, until
/// `wait` runs out; any other answer, refusal or success, comes back unmapped as the inner result.
/// The whole retry is bounded by `wait` so a hung Attach cannot hold the run; the outer error is
/// only that timeout.
pub async fn retry_while_down<T, Fut>(
    wait: Duration,
    retry: impl Fn(&ClientError) -> bool,
    mut attempt: impl FnMut() -> Fut,
) -> Result<Result<T, ClientError>>
where
    Fut: Future<Output = Result<T, ClientError>>,
{
    let mut last = String::from("no attempt finished");
    let outcome = tokio::time::timeout(wait, async {
        loop {
            match attempt().await {
                Err(error) if retry(&error) => {
                    last = error.to_string();
                    tokio::time::sleep(REATTACH_POLL).await;
                }
                answer => return answer,
            }
        }
    })
    .await;
    match outcome {
        Ok(answer) => Ok(answer),
        Err(_) => bail!(
            "the daemon did not answer the reattach within {} ms: {last}",
            wait.as_millis()
        ),
    }
}

/// The reply a snapshot holds for its latest turn: the last assistant message after the latest user
/// message.
fn turn_reply(messages: &[Message]) -> Option<Message> {
    messages
        .iter()
        .rev()
        .take_while(|message| !matches!(message, Message::User(_)))
        .find(|message| matches!(message, Message::Assistant(_)))
        .cloned()
}

/// The reply a reattach snapshot holds that the run still has to forward. `forwarded` is the last
/// reply the run forwarded for the turn: a snapshot holding that same message repeats a delivered
/// reply, so nothing is emitted. A different message is new, whatever turn id it came with.
fn missed_reply(
    reattached: &Option<Option<Message>>,
    forwarded: Option<&Message>,
) -> Option<AgentEvent> {
    match reattached {
        Some(Some(message)) if forwarded != Some(message) => Some(AgentEvent::MessageEnd {
            message: message.clone(),
        }),
        _ => None,
    }
}

/// A held session runs with the options it was opened with, so a flag that would change them is
/// an error, `--model` and `--account` included. `--profile` is the one exception: the session's own profile already governs the run.
fn refuse_per_run_options(
    model: Option<&str>,
    account: Option<&str>,
    flags: &SessionFlags<'_>,
) -> Result<()> {
    if model.is_some() || account.is_some() {
        bail!(
            "per-run options cannot be used with a session the daemon holds: it runs with the options it was opened with"
        );
    }
    if flags.name.is_some() {
        bail!("--name cannot be used with a session the daemon holds");
    }
    let overrides = RunOverrides {
        profile: None,
        print: false,
        ..flags.overrides.clone()
    };
    if overrides != RunOverrides::default() {
        bail!(
            "per-run options cannot be used with a session the daemon holds: it runs with the options it was opened with"
        );
    }
    Ok(())
}

/// The daemon's reply to an op, as an error when the daemon refused it. `Host::call` hands refusals
/// back as replies, so every call checks for them here.
fn answered(response: ServerMsg) -> Result<ServerMsg> {
    match response {
        ServerMsg::Error { message, .. } => Err(anyhow!(message)),
        other => Ok(other),
    }
}

/// Answers an ask with no answers. Every attached client sees an ask, so the first answer wins and
/// a refusal from the daemon means another client answered it, which is not an error for this run.
async fn answer_empty(host: &Host, ask: u64) -> Result<()> {
    host.call(Op::Answer(commands::answer::AnswerOp {
        ask,
        session: None,
        answers: Vec::new(),
    }))
    .await?;
    Ok(())
}

impl Held {
    /// True once the connection to the daemon has closed, or while it has no session attached
    /// because a reattach did not finish, so a request on it is never sent.
    pub fn is_closed(&self) -> bool {
        self.host.is_closed() || self.unattached.borrow().is_some()
    }

    /// Opens this same session on the daemon that answers now, starting one when due. `None` when
    /// no daemon answers. A turn the run was cancelled out of while it reattached is stopped once
    /// the session is attached again, if the daemon still runs it.
    pub async fn reconnect(
        &self,
        trust_override: Option<bool>,
        flags: &SessionFlags<'_>,
        daemon: &dyn DaemonPort,
    ) -> Result<Option<Held>> {
        let target = Target::Id {
            id: self.session.clone(),
        };
        let Some((held, snapshot)) =
            connect_at(None, None, trust_override, flags, daemon, target).await?
        else {
            return Ok(None);
        };
        let unreached = self.unattached.borrow().clone();
        if let Some(turn) = unreached
            && snapshot.status.turn.as_ref() == Some(&turn)
        {
            let cancelled = CancellationToken::new();
            cancelled.cancel();
            if let Err(error) = held
                .follow(&turn, Some(snapshot), false, &cancelled, &mut |_| {})
                .await
            {
                eprintln!("frank: warning: the cancelled turn was not stopped: {error:#}");
            }
        }
        Ok(Some(held))
    }

    /// Asks the daemon which of `texts` names a `/name` the session does not know, and returns the
    /// refusal line of the first one. A held run refuses every message before the first turn, as the
    /// direct path does, so the run asks for all of them before it sends any.
    pub async fn check_messages(&self, texts: &[String]) -> Result<Option<String>> {
        // A daemon without the capability keeps the per-prompt refusal, as before minor 20.
        if !self.check_commands {
            return Ok(None);
        }
        let accepted = self
            .host
            .call(Op::Rpc(commands::rpc::Rpc {
                command: serde_json::json!({"type": "check_commands", "texts": texts}).to_string(),
            }))
            .await?;
        match answered(accepted)? {
            ServerMsg::Rpc { response, .. } if response.success => Ok(response
                .data
                .as_ref()
                .and_then(|data| data.get("unknown"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)),
            ServerMsg::Rpc { response, .. } => bail!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "the command check was refused".to_owned())
            ),
            other => bail!("expected an rpc reply, got {other:?}"),
        }
    }

    /// Sends one prompt and forwards the turn's events to `on_event` until the daemon ends the turn.
    /// Cancelling `cancel` aborts the turn on the daemon, as cancelling a local run aborts its turn.
    /// Returns the error the turn ended with, if it ended with one.
    pub async fn prompt(
        &self,
        text: &str,
        images: Vec<frank_types::ImageContent>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Option<String>> {
        // Events queued before this prompt belong to earlier turns, so a joined turn's events start here.
        self.host.discard_broadcasts().await;
        let accepted = self
            .host
            .call(Op::Rpc(commands::rpc::Rpc {
                command: serde_json::to_string(&RpcCommand::Prompt(Prompt {
                    message: text.to_owned(),
                    images,
                    streaming_behavior: None,
                    client_id: None,
                    source: frank_types::hook::PromptSource::Interactive,
                }))?,
            }))
            .await?;
        let (turn, joined) = match answered(accepted)? {
            ServerMsg::Rpc { response, .. } if response.success => {
                let data = response.data.as_ref();
                let turn = data
                    .and_then(|data| data.get("turn"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| anyhow!("the daemon's prompt reply names no turn"))?;
                // A queued line runs inside the turn it joined, which this client did not start.
                let joined = data
                    .and_then(|data| data.get("disposition"))
                    .and_then(serde_json::Value::as_str)
                    == Some("queued");
                (turn, joined)
            }
            ServerMsg::Rpc { response, .. } => bail!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "the prompt was refused".to_owned())
            ),
            other => bail!("expected an rpc reply, got {other:?}"),
        };
        self.follow(&turn, None, joined, cancel, on_event)
            .await
            .map(|ended| ended.error)
    }

    /// Forwards the events of `turn` to `on_event` until the daemon ends it, and returns the turn the
    /// daemon ended, which a reattach can change, with its error. A connection the daemon closes
    /// mid-turn is redialed in place, so the run follows the turn to its end. `attached` is a
    /// reattach the caller made already, applied before the first wait. `joined` says the turn is one a
    /// queued prompt joined, so its events count from the start: the daemon's status for it went out
    /// before this client asked, and no status names it again.
    pub async fn follow(
        &self,
        turn: &str,
        attached: Option<SessionSnapshot>,
        joined: bool,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<Ended> {
        let mut turn = turn.to_owned();
        let mut pending = attached;
        // Another client's turn may have ended, events and all, between this client's attach and
        // a new prompt, so a new turn's events count only once the daemon's status names it.
        let mut mine = joined;
        let mut cancelled = false;
        // Set once the run has reattached: the reply the reattach snapshot holds, if any. A reply
        // forwarded live after the reattach is newer than it, so it is cleared then.
        let mut reattached: Option<Option<Message>> = None;
        // The last reply this run forwarded for the followed turn, by identity.
        let mut forwarded_end: Option<Message> = None;
        let mut silent_closes: u32 = 0;
        loop {
            if let Some(snapshot) = pending.take() {
                reattached = Some(turn_reply(&snapshot.messages));
                match snapshot.status.turn {
                    // A replacement numbers the turn it resumes from its own counter, so the id it
                    // reports is the turn to follow.
                    Some(running) => {
                        if running != turn {
                            forwarded_end = None;
                        }
                        turn = running;
                        mine = true;
                    }
                    // No turn is in flight: it ended while the run was detached. The snapshot's reply
                    // for it proves success; without one the outcome cannot be confirmed.
                    None => {
                        if !matches!(reattached, Some(Some(_))) {
                            return Ok(Ended {
                                turn,
                                error: Some(UNKNOWN_OUTCOME.to_owned()),
                            });
                        }
                        if let Some(event) = missed_reply(&reattached, forwarded_end.as_ref()) {
                            on_event(event);
                        }
                        return Ok(Ended { turn, error: None });
                    }
                }
            }
            tokio::select! {
                () = cancel.cancelled(), if !cancelled => {
                    cancelled = true;
                    answered(self.host.call(Op::Cancel(commands::cancel::Cancel { session: None })).await?)?;
                }
                broadcast = self.host.next_broadcast() => match broadcast {
                    Some(broadcast) => {
                        silent_closes = 0;
                        match broadcast {
                            Broadcast::Status { status, .. } if status.turn.as_deref() == Some(turn.as_str()) => mine = true,
                            Broadcast::Event(event) if mine => {
                                if let AgentEvent::MessageEnd { message } = &*event {
                                    forwarded_end = Some(message.clone());
                                    reattached = None;
                                }
                                on_event(*event);
                            }
                            Broadcast::Ask { ask, .. } if mine => answer_empty(&self.host, ask).await?,
                            Broadcast::TurnEnded { turn: ended, error } if ended == turn => {
                                if let Some(event) = missed_reply(&reattached, forwarded_end.as_ref()) { on_event(event); }
                                let error = if CompactionFailed::is_notice(&error) { if let Some(f) = error.as_deref().and_then(CompactionFailed::from_error_text) { eprintln!("frank: warning: {f}"); } None } else { error };
                                return Ok(Ended { turn, error });
                            }
                            Broadcast::Resync { missed } => pending = Some(self.resync(&turn, missed, cancel).await?),
                            _ => {}
                        }
                    }
                    None => {
                        silent_closes += 1;
                        if silent_closes >= MAX_SILENT_CLOSES {
                            bail!("the daemon closed the connection {silent_closes} times in a row before it sent anything, so the run gave up");
                        }
                        // Without the pause a daemon that drops every connection is dialed in a tight loop.
                        tokio::time::sleep(REATTACH_POLL).await;
                        pending = Some(self.reattach(&turn, cancel).await?);
                    }
                },
            }
        }
    }

    /// Dials `socket` and attaches to `session`, for a run with no connection of its own to rejoin.
    /// `frank daemon send` uses it when its connection closes mid-turn. A daemon still coming back
    /// up has `reattach_wait` to answer before the reattach fails. The caller passes the attach
    /// window and the queue depth it already loaded.
    pub async fn reattached(
        socket: &Path,
        session: &str,
        attach_max_bytes: usize,
        reattach_wait: Duration,
        subscriber_queue_depth: usize,
    ) -> Result<(Held, SessionSnapshot)> {
        let (host, (snapshot, header, check_commands)) =
            retry_while_down(reattach_wait, connection_cut, move || async move {
                let host = Host::connect(socket, subscriber_queue_depth).await?;
                let attached = hello_and_attach(&host, session, attach_max_bytes).await?;
                Ok::<_, ClientError>((host, attached))
            })
            .await??;
        let held = Held {
            host: Rc::new(host),
            socket: socket.to_owned(),
            session: session.to_owned(),
            reattach_wait,
            attach_max_bytes,
            header,
            check_commands,
            unattached: RefCell::new(None),
        };
        Ok((held, snapshot))
    }

    /// The session's header from the attach reply, or `None` when the daemon sent none.
    pub fn header(&self) -> Option<&serde_json::Value> {
        self.header.as_ref()
    }

    /// Rejoins the daemon on the run's socket and attaches within the reattach window. A cancel
    /// meanwhile ends the run, and the daemon keeps the turn running. `turn` is the turn being
    /// followed, held in `unattached` until the attach succeeds.
    async fn reattach(&self, turn: &str, cancel: &CancellationToken) -> Result<SessionSnapshot> {
        *self.unattached.borrow_mut() = Some(turn.to_owned());
        let attached = tokio::select! {
            attached = self.redial() => attached,
            () = cancel.cancelled() => bail!(
                "the run was cancelled while it reattached to the daemon, which keeps the turn running"
            ),
        };
        if attached.is_ok() {
            *self.unattached.borrow_mut() = None;
        }
        attached
    }

    /// Recovers from a `Resync`: the daemon dropped `missed` events while the run was attached, so the
    /// run reattaches and takes the session's snapshot, as a reconnect does.
    async fn resync(
        &self,
        turn: &str,
        missed: u64,
        cancel: &CancellationToken,
    ) -> Result<SessionSnapshot> {
        eprintln!(
            "frank: the daemon dropped {missed} events for this run because its queue was full; the run reattached and refetched the session"
        );
        self.reattach(turn, cancel).await
    }

    async fn redial(&self) -> Result<SessionSnapshot> {
        let (snapshot, _, _) =
            retry_while_down(self.reattach_wait, connection_cut, move || async move {
                self.host.rejoin(&self.socket).await?;
                hello_and_attach(&self.host, &self.session, self.attach_max_bytes).await
            })
            .await??;
        Ok(snapshot)
    }
}
