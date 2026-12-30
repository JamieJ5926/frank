// Source: none (new code)

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use frank_daemon_control::{attach, daemon, headless_resume, session_ctl};
use frank_headless::held::Held;
use frank_rpc::client::ClientError;
use frank_rpc::protocol::{SessionSnapshot, Target};
use frank_runtime::runtime::SessionFlags;
use frank_runtime::runtime::setup::fork_for_daemon;
use frank_settings::rpc::RpcSettings;
use frank_types::{AgentEvent, ApprovalMode, AssistantMessage, Message};
use tokio_util::sync::CancellationToken;

use super::exit_code;
use crate::daemon_args::{DaemonArgs, DaemonCmd};

/// Runs one `frank daemon` verb. `send` takes its own `--approval-mode`, `ps` and `attach` read the
/// top-level `--endpoint` (`endpoint`), and `rpc` takes none.
pub(crate) async fn run(
    args: &DaemonArgs,
    endpoint: Option<&str>,
    trust_override: Option<bool>,
) -> ExitCode {
    match &args.cmd {
        DaemonCmd::Start { foreground, safe } => {
            lifecycle(
                daemon::DaemonCmd::Start {
                    foreground: *foreground,
                    safe: *safe,
                },
                trust_override,
            )
            .await
        }
        DaemonCmd::Status { json } => {
            lifecycle(daemon::DaemonCmd::Status { json: *json }, trust_override).await
        }
        DaemonCmd::Stop { force } => {
            lifecycle(daemon::DaemonCmd::Stop { force: *force }, trust_override).await
        }
        DaemonCmd::Restart => lifecycle(daemon::DaemonCmd::Restart, trust_override).await,
        DaemonCmd::Pause { cancel } => {
            lifecycle(daemon::DaemonCmd::Pause { cancel: *cancel }, trust_override).await
        }
        DaemonCmd::Resume => lifecycle(daemon::DaemonCmd::Resume, trust_override).await,
        DaemonCmd::Log { restarts } => {
            lifecycle(
                daemon::DaemonCmd::Log {
                    restarts: *restarts,
                },
                trust_override,
            )
            .await
        }
        DaemonCmd::InstallService => {
            lifecycle(daemon::DaemonCmd::InstallService, trust_override).await
        }
        DaemonCmd::Refresh(refresh) => exit_code(
            session_ctl::refresh::<CliInstalled>(
                trust_override,
                refresh.session.clone(),
                refresh.all,
                refresh.check,
            )
            .await,
        ),
        DaemonCmd::Reload(reload) => exit_code(
            session_ctl::reload::<CliReloadLog>(trust_override, reload.force, false, Some(requester()))
                .await,
        ),
        DaemonCmd::Ps { json } => {
            exit_code(session_ctl::ps(trust_override, *json, endpoint).await)
        }
        DaemonCmd::Feed => exit_code(session_ctl::feed(trust_override).await),
        DaemonCmd::Send {
            session,
            continue_session,
            new,
            model,
            thinking,
            profile,
            name,
            approval_mode,
            cwd,
            plan,
            json,
            stream,
            no_wait,
            text,
        } => {
            let options = session_ctl::SendOptions {
                session: session.clone(),
                continue_session: *continue_session,
                new: *new,
                model: model.clone(),
                thinking: *thinking,
                profile: profile.clone(),
                name: name.clone(),
                approval_mode: approval_mode.as_deref().map(approval_mode_of),
                cwd: cwd.clone(),
                plan: *plan,
                json: *json,
                stream: *stream,
                no_wait: *no_wait,
            };
            exit_code(
                session_ctl::send::<CliTranscript, CliHeld>(trust_override, &options, text).await,
            )
        }
        DaemonCmd::Steer { session, text } => {
            exit_code(session_ctl::steer(trust_override, session, text).await)
        }
        DaemonCmd::Cancel { session } => {
            exit_code(session_ctl::cancel(trust_override, session).await)
        }
        DaemonCmd::Close { session } => {
            exit_code(session_ctl::close(trust_override, session).await)
        }
        DaemonCmd::Asks { session, json } => {
            exit_code(session_ctl::asks(trust_override, session.as_deref(), *json).await)
        }
        DaemonCmd::Answer {
            ask,
            session,
            answers,
        } => {
            exit_code(session_ctl::answer(trust_override, *ask, session.as_deref(), answers).await)
        }
        DaemonCmd::Attach {
            session,
            json,
            once,
            message,
        } => exit_code(
            attach::run(trust_override, session, *json, *once, message.as_deref(), endpoint).await,
        ),
        DaemonCmd::Rpc { session, new, cwd } => {
            exit_code(rpc(trust_override, &rpc_options(session.clone(), *new, cwd.clone()), None).await)
        }
    }
}

pub(crate) async fn lifecycle(cmd: daemon::DaemonCmd, trust_override: Option<bool>) -> ExitCode {
    daemon::run::<CliInstalled>(cmd, trust_override).await
}

/// The options `frank daemon rpc` and `frank --mode rpc` open their session with.
fn rpc_options(session: Option<String>, new: bool, cwd: Option<std::path::PathBuf>) -> session_ctl::SendOptions {
    session_ctl::SendOptions {
        session,
        continue_session: false,
        new,
        model: None,
        thinking: None,
        profile: None,
        name: None,
        approval_mode: None,
        cwd,
        plan: false,
        json: false,
        stream: false,
        no_wait: false,
    }
}

/// `frank --mode rpc`: the session `frank daemon rpc` opens with no flags, or, with `--fork`, a copy
/// of the named session. `--approval-mode` goes with the open; no other session flag is read.
pub(crate) async fn rpc_mode(trust_override: Option<bool>, flags: &SessionFlags<'_>) -> ExitCode {
    let mut options = rpc_options(None, false, None);
    options.approval_mode = flags.overrides.approval_mode;
    exit_code(rpc(trust_override, &options, Some(flags)).await)
}

/// Opens the session on the running daemon and serves stdin's commands on it.
async fn rpc(
    trust_override: Option<bool>,
    options: &session_ctl::SendOptions,
    flags: Option<&SessionFlags<'_>>,
) -> Result<()> {
    let daemon = session_ctl::daemon(trust_override)?;
    let mut client = daemon.client().await?;
    let mut request = headless_resume::open_request(&daemon.setup, trust_override, options);
    if let Some(cwd) = &options.cwd {
        request.cwd = std::env::current_dir()?.join(cwd);
    }
    // The fork copy's owner: it removes the copy unless the daemon may hold it.
    let mut guard = None;
    // The chat's `--fork`: the copy is made here and the daemon opens it by id. It comes after the
    // connect, so a daemon that cannot be reached leaves no copy behind.
    if let Some(flags) = flags
        && let Some(fork) = flags.fork
    {
        let setup = &daemon.setup;
        let copy = fork_for_daemon(
            flags.session_dir.map(Path::to_path_buf),
            setup.app.session_dir_env.clone(),
            setup.loaded.settings.session_dir.clone(),
            setup.cwd.clone(),
            setup.agent_dir.join(&setup.app.sessions_dir_name),
            fork.to_owned(),
        )?;
        guard = Some(copy.copy);
        request.target = Target::Id { id: copy.id };
        request.session_dir = Some(copy.dir);
        // The copy keeps its parent's model, so `defaultModel` does not override it.
        request.model = None;
    }
    let rpc = daemon.setup.loaded.settings.get::<RpcSettings>();
    let opened = client
        .open_marked(request, || {
            if let Some(guard) = &guard {
                guard.keep();
            }
        })
        .await;
    if let (Err(ClientError::Daemon { .. }), Some(guard)) = (&opened, &guard) {
        guard.discard();
    }
    opened?;
    frank_headless::daemon_rpc::run(client, rpc.max_record_bytes, rpc.stdin_queue_depth).await
}

/// The `--approval-mode` value as the approval mode it names.
fn approval_mode_of(mode: &str) -> ApprovalMode {
    match mode {
        "always-ask" => ApprovalMode::AlwaysAsk,
        "write" => ApprovalMode::Write,
        "project" => ApprovalMode::Project,
        _ => ApprovalMode::Yolo,
    }
}

/// Who runs this reload, for the daemon's exit line: the session whose bash tool ran it (`LAND_TRANSCRIPT`,
/// set only in a lane's bash, so a chat turn's reload names its pid), else this process's pid; then the command.
fn requester() -> String {
    let who = match std::env::var("LAND_TRANSCRIPT") {
        Ok(transcript) if !transcript.is_empty() => format!("session {transcript}"),
        _ => format!("pid {}", std::process::id()),
    };
    let command = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    format!("{who}, command `frank {command}`")
}

/// The installed `frank` build the daemon verbs probe.
struct CliInstalled;

impl session_ctl::InstalledVersion for CliInstalled {
    fn probe_version(exe: &Path) -> Result<String, String> {
        frank_update::update::version_line(exe)
    }

    fn version_sha(line: &str) -> Option<&str> {
        line.rsplit_once('(')
            .and_then(|(_, rest)| rest.strip_suffix(')'))
    }
}

/// The reload log the forced reload reads its decision from.
struct CliReloadLog;

impl session_ctl::ReloadLog for CliReloadLog {
    fn last_reload_decision(log: &Path) -> Option<String> {
        frank_update::update_cmd::last_reload_decision(log)
    }
}

/// The chat's transcript text `send` prints.
struct CliTranscript;

impl session_ctl::Transcript for CliTranscript {
    fn message_line(message: &Message) -> Option<(&'static str, String)> {
        attach::message_line(message)
    }

    fn refusal_text(reply: &AssistantMessage) -> String {
        frank_headless::run::refusal_text(reply)
    }
}

/// The held turn `send` follows when its connection is cut.
struct CliHeld(Held);

impl session_ctl::HeldTurn for CliHeld {
    fn connection_cut(error: &ClientError) -> bool {
        frank_headless::held::connection_cut(error)
    }

    async fn reattached(
        socket: &Path,
        session: &str,
        attach_max_bytes: usize,
        reattach_wait: Duration,
        subscriber_queue_depth: usize,
    ) -> Result<(Self, SessionSnapshot)> {
        let (held, snapshot) = Held::reattached(
            socket,
            session,
            attach_max_bytes,
            reattach_wait,
            subscriber_queue_depth,
        )
        .await?;
        Ok((CliHeld(held), snapshot))
    }

    async fn follow(
        &self,
        turn: &str,
        attached: Option<SessionSnapshot>,
        joined: bool,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(AgentEvent),
    ) -> Result<session_ctl::Ended> {
        let ended = self
            .0
            .follow(turn, attached, joined, cancel, on_event)
            .await?;
        Ok(session_ctl::Ended {
            turn: ended.turn,
            error: ended.error,
        })
    }
}
