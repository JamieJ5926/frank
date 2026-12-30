use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use frank_rpc::port::ModelChoice;
use frank_runtime::runtime::setup::Setup;
use frank_settings::daemon::DaemonSettings;
use frank_settings::remote::MachinesSettings;
use frank_rpc::client::TcpClient;
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::status::Status;
use frank_rpc::protocol::ErrorCode;
use frank_tui::autocomplete::ArgumentCompletions;

use super::entries::{Command, CommandDef, Timing, word_completions};
use super::thinking::ThinkingLevels;
use crate::app::{Next, Ui};
use frank_chat_remote::remote::RemoteChat as Chat;

pub(super) const DEFS: &[CommandDef] = &[CommandDef {
    command: Command::Attach,
    timing: Timing::Queues {
        why: "moves this chat to another daemon, so the reply is finished and saved first",
    },
    name: "attach",
    description: "Go on with this chat on another machine, or back here with local; add own to open that machine's own chat instead",
    argument_hint: Some("<machine|local> [own]"),
    arguments,
}];

fn arguments(_: Arc<Vec<ModelChoice>>, _: ThinkingLevels) -> Option<ArgumentCompletions> {
    Some(word_completions(&["local"]))
}

/// Where a `/attach` that passed every check that changes nothing goes.
/// `own` opens the chat that machine has itself and leaves this one behind.
enum Target {
    Home { own: bool },
    Peer(Peer),
}

struct Peer {
    name: String,
    addr: String,
    token: String,
    wait: Duration,
    relay: bool,
    own: bool,
}

/// The row for a `/attach` that moves nothing.
enum Refusal {
    Error(String),
    Notice(String),
}

impl Refusal {
    fn print(self, ui: &mut Ui<'_>) {
        match self {
            Refusal::Error(row) => ui.state.push_error(row),
            Refusal::Notice(row) => ui.state.push_notice(row),
        }
    }
}

/// Every `/attach` check that has no side effect: the argument, the chat's peer, settings and the
/// token file.
fn check(chat: &Chat, rest: &str) -> Result<Target, Refusal> {
    let words: Vec<&str> = rest.split_whitespace().collect();
    let (name, own) = match words[..] {
        [name] => (name, false),
        [name, "own"] => (name, true),
        _ => return Err(Refusal::Error("usage: /attach <machine|local> [own]".to_owned())),
    };
    match chat.peer_name() {
        None if name == "local" => {
            return Err(Refusal::Notice("this chat is running on the local daemon".to_owned()));
        }
        Some(_) if name == "local" => return Ok(Target::Home { own }),
        Some(peer) if peer == name && !own => {
            return Err(Refusal::Notice(format!("this chat is already running on {name}")));
        }
        _ => {}
    }
    let setup = Setup::load(chat.trust_override()).map_err(|error| {
        Refusal::Error(format!("/attach: cannot load settings: {error:#}"))
    })?;
    let machines = setup.loaded.settings.get::<MachinesSettings>();
    let Some(machine) = machines.get(name) else {
        return Err(Refusal::Error(format!(
            "/attach: no machine named {name}; machines are set as [machines.{name}] in settings"
        )));
    };
    let Some(addr) = machines.listen(name).map(str::to_owned) else {
        return Err(Refusal::Error(format!(
            "/attach: {name} has no listen set; set machines.{name}.listen to the ip:port its daemon listens on"
        )));
    };
    let Some(path) = machines.token_file(name).map(<_>::to_owned) else {
        return Err(Refusal::Error(format!(
            "/attach: {name} has no tokenFile set; point machines.{name}.tokenFile at the file holding its host token"
        )));
    };
    let token = match std::fs::read_to_string(&path) {
        Ok(token) => token.trim().to_owned(),
        Err(error) => {
            return Err(Refusal::Error(format!(
                "/attach: cannot read {name}'s host token from {}: {error}",
                path.display()
            )));
        }
    };
    if token.is_empty() {
        return Err(Refusal::Error(format!(
            "/attach: {name}'s host token file {} is empty",
            path.display()
        )));
    }
    // Every pre-flight step is bounded, so a peer that never answers cannot hold the chat loop:
    // the wait is the dial window a rejoin uses (twice daemon.startTimeoutMs).
    let wait = setup
        .loaded
        .settings
        .get::<DaemonSettings>()
        .reattach_wait();
    Ok(Target::Peer(Peer {
        name: name.to_owned(),
        addr,
        token,
        wait,
        relay: machine.relay_socket.is_some(),
        own,
    }))
}

impl Ui<'_> {
    /// Prints the row of a `/attach` that would move nothing and returns true; a `/attach` that
    /// moves the chat prints nothing and returns false.
    pub(in crate) fn refuse_attach(&mut self, chat: &Chat, rest: &str) -> bool {
        match check(chat, rest) {
            Ok(_) => false,
            Err(refusal) => {
                refusal.print(self);
                true
            }
        }
    }
}

/// `/attach <machine|local> [own]`: moves this chat to a peer machine's daemon, or back to the local one.
pub(in crate) async fn run(ui: &mut Ui<'_>, chat: &mut Chat, rest: &str) -> Result<Next> {
    // The drawn rows are this session's: a move away from it has to start from that.
    ui.sync_report_session(chat);
    let checked = check(chat, rest);
    if checked.is_ok() {
        // A verdict answered on the daemon being left goes there before the chat moves.
        ui.flush_peer_verdicts(chat).await;
    }
    match checked {
        Err(refusal) => refusal.print(ui),
        Ok(Target::Home { own }) => match chat.attach_home(own).await {
            Ok(moved) => {
                ui.state
                    .push_notice("this chat is running on the local daemon again".to_owned());
                if let Some(session) = moved.left {
                    ui.state.push_notice(format!(
                        "the messages of the chat you were in stay on the other machine, in session {session}"
                    ));
                }
                push_changed_model(ui, "this machine", moved.model);
            }
            Err(error) => push_failure(ui, "local", &error),
        },
        Ok(Target::Peer(peer)) => attach_machine(ui, chat, &peer).await,
    }
    // A verdict answered on the daemon being left never goes to the one the chat now runs on.
    ui.state.drop_peer_verdicts_not_for(chat.approval_owner().as_deref());
    // The tickets come from the daemon the chat now runs on, so the next poll reads them from there.
    ui.arm_approval_poll();
    // The transcript is not redrawn, so this also leaves the drawn cards to the session being left.
    ui.sync_report_session(chat);
    ui.sync_model_view(chat);
    Ok(Next::Idle)
}

/// Says why the move failed. The reason is a notice row, because an error row folds to its first line
/// (`collapsedErrorLines`) and would hide the session files the reason names.
fn push_failure(ui: &mut Ui<'_>, machine: &str, error: &anyhow::Error) {
    ui.state
        .push_error(format!("/attach: moving this chat to {machine} failed"));
    ui.state.push_notice(format!("{error:#}"));
}

/// Says that the machine opened the chat on another model than the one it ran on.
fn push_changed_model(ui: &mut Ui<'_>, machine: &str, model: Option<(String, String)>) {
    if let Some((wanted, now)) = model {
        ui.state.push_notice(format!(
            "{machine} did not take the model {wanted}; this chat now runs on {now}"
        ));
    }
}

async fn attach_machine(ui: &mut Ui<'_>, chat: &Chat, peer: &Peer) {
    let Peer {
        name,
        addr,
        token,
        wait,
        relay,
        own,
    } = peer;
    let wait = *wait;
    let mut client = match tokio::time::timeout(wait, TcpClient::connect(addr)).await {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => {
            ui.state.push_error(format!(
                "/attach: {name} is unreachable at {addr}: {error}"
            ));
            return;
        }
        Err(_) => {
            ui.state.push_error(format!(
                "/attach: {name} did not answer at {addr} within {wait:?}"
            ));
            return;
        }
    };
    client = client.host_token(token.clone());
    match tokio::time::timeout(wait, client.hello()).await {
        Err(_) => {
            ui.state.push_error(format!(
                "/attach: {name} did not answer its hello within {wait:?}"
            ));
            return;
        }
        Ok(Err(frank_rpc::client::ClientError::Daemon {
            code: Some(ErrorCode::Unauthorized),
            ..
        })) => {
            ui.state.push_error(format!(
                "/attach: {name} refused the host token; run frank host token on {name} and point machines.{name}.tokenFile at it"
            ));
            return;
        }
        Ok(Err(error)) => {
            ui.state
                .push_error(format!("/attach: {name} refused the chat: {error}"));
            return;
        }
        Ok(Ok(_)) => {}
    }
    let status = match tokio::time::timeout(wait, client.call(Op::Status(Status {}))).await {
        Ok(Ok(frank_rpc::protocol::ServerMsg::DaemonStatus { status, .. })) => status,
        Ok(Ok(other)) => {
            ui.state.push_error(format!(
                "/attach: {name} answered its status with {other:?}"
            ));
            return;
        }
        Ok(Err(error)) => {
            ui.state
                .push_error(format!("/attach: {name} could not report its build: {error}"));
            return;
        }
        Err(_) => {
            ui.state.push_error(format!(
                "/attach: {name} did not answer its status within {wait:?}"
            ));
            return;
        }
    };
    if let Some(ours) = chat.build()
        && status.build != ours
    {
        ui.state.push_error(format!(
            "/attach: {name} runs build {}, not {ours}; run frank host update {name}",
            status.build
        ));
        return;
    }
    drop(client);
    if *relay && let Err(error) = chat.ship_relays(name, wait, !*own).await {
        ui.state.push_notice(format!(
            "/attach: could not set up the relay for {name}: {error:#}; the chat stays where it was"
        ));
        return;
    }
    match chat.attach_peer(name, addr, token, *own).await {
        Ok(moved) => {
            ui.state.push_notice(format!("this chat now runs on {name}"));
            push_changed_model(ui, name, moved.model);
        }
        Err(error) => push_failure(ui, name, &error),
    }
}
