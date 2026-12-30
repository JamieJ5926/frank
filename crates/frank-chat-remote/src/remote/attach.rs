//! Attach, reattach, rejoin, and the session pick that runs off the chat loop.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use frank_rpc::client::ClientError;
use frank_rpc::commands::stdio::session_lines::{SavedLines, SessionLines};
use frank_rpc::commands::stdio::switch_session::SwitchSession;
use frank_rpc::commands::{
    self,
    entries::{Op, RpcCommand},
    open::OpenRequest,
};
use frank_rpc::host::Host;
use frank_rpc::host::REATTACH_POLL;
use frank_rpc::protocol::{SessionSnapshot, Target};
use serde_json::Value;

use super::{
    Attached, DaemonId, Link, Local, Peer, QueuedMessages, Rejoin, SwitchJob, Switched, ThinkingRow,
    Turns,
};

use super::connection::{call_rpc, connection_cut, daemon_down};
use frank_session::session::ForkCopyGuard;

/// A rejoin attempt that did not join. A lost connection is retried until a daemon answers. Any
/// other failure is an answer from a daemon: it is retried until the reattach wait has passed, and
/// ends the rejoin at once only when the answering daemon's pid differs from the one before.
enum Miss {
    Lost(anyhow::Error),
    Answer(anyhow::Error),
    /// Another attach took the chat while this rejoin ran; the rejoin stops and leaves the link to it.
    Superseded,
}

impl Miss {
    fn of(error: anyhow::Error) -> Self {
        let text = error.to_string();
        // A busy session and a call past its deadline are transient: the rejoin retries them, not latches them.
        if connection_cut(&error)
            || text.starts_with(super::connection::SESSION_BUSY)
            || text.contains(frank_rpc::host::CALL_TIMED_OUT)
        {
            Self::Lost(error)
        } else {
            Self::Answer(error)
        }
    }
}

/// What a move to another machine leaves for the chat to say.
#[derive(Debug, Default)]
pub struct Moved {
    /// The model the chat ran on and the one it runs on now, when the machine took it on another.
    pub model: Option<(String, String)>,
    /// The session a return left on the peer, when its messages were not brought home.
    pub left: Option<String>,
}

/// A chat on its way to another machine: its session as the daemon it leaves has it on disk.
struct Carried {
    saved: SavedLines,
    model: Option<String>,
}

/// The error for a reply that is not the attached snapshot. The daemon's own refusal is its message
/// alone; any other reply is named.
fn reply_error(reply: frank_rpc::protocol::ServerMsg) -> anyhow::Error {
    match reply {
        frank_rpc::protocol::ServerMsg::Error { message, .. } => anyhow!(message),
        other => anyhow!("expected an attached reply, got {other:?}"),
    }
}

impl super::SwitchJob {
    /// The task's answer once it ends. The loop waits on this beside its own drawing, then installs
    /// it with [`RemoteChat::finish_switch`].
    pub async fn done(&mut self) -> Result<Switched> {
        (&mut self.0)
            .await
            .map_err(|error| anyhow!("the session switch task: {error}"))?
    }
}

impl super::ChatInner {
    /// Attaches to the session `id` the daemon holds.
    pub async fn attach(
        socket: &Path,
        id: &str,
        build: Option<&'static str>,
        local: Local,
        trust_override: Option<bool>,
    ) -> Result<super::RemoteChat> {
        let host = Host::connect(socket, local.subscriber_queue_depth)
            .await
            .map_err(daemon_down)?;
        let mut chat = Self::unattached(Some(host), socket.to_path_buf(), local, trust_override);
        chat.build = build;
        chat.handshake().await?;
        let snapshot = match chat
            .host()?
            .call(Op::Attach(commands::attach::Attach {
                session: id.to_owned(),
                build: chat.build.map(str::to_owned),
                max_bytes: chat.attach_window(), interactive: true, print: false,
            }))
            .await
            .map_err(daemon_down)?
        {
            frank_rpc::protocol::ServerMsg::Attached { session, warnings, .. } => {
                for warning in warnings {
                    chat.forward_warning(warning);
                }
                *session
            }
            other => return Err(reply_error(other)),
        };
        chat.adopt(&snapshot);
        chat.adopt_attached(&snapshot);
        chat.refresh_with_window().await?;
        Ok(std::rc::Rc::new(chat))
    }
    /// Opens `request` on the connection. The attach window's budget is set here, so every open,
    /// the first one of a chat and a fresh session alike, asks for the same window. `copy` is the
    /// fork copy the chat opens: once the open is written the daemon may hold it, so it is kept.
    pub(super) async fn open(
        &self,
        request: OpenRequest,
        copy: Option<&ForkCopyGuard>,
    ) -> Result<SessionSnapshot> {
        let request = OpenRequest {
            max_bytes: self.attach_window(),
            ..request
        };
        if let Some(copy) = copy {
            copy.keep();
        }
        match self.host()?.call(Op::Open(request)).await? {
            frank_rpc::protocol::ServerMsg::Attached { session, warnings, .. } => {
                for warning in warnings {
                    self.forward_warning(warning);
                }
                Ok(*session)
            }
            // The daemon's refusal is typed as one, so a caller can tell it from a reply it could not read.
            frank_rpc::protocol::ServerMsg::Error { code, message, .. } => {
                Err(anyhow::Error::new(frank_rpc::client::ClientError::Daemon {
                    code,
                    message,
                }))
            }
            other => Err(reply_error(other)),
        }
    }
    /// Fills the parts of the mirror the attach snapshot alone carries, so the first refresh has
    /// the model and history even when it fails.
    pub(super) fn adopt(&self, snapshot: &SessionSnapshot) {
        let mut mirror = self.mirror.borrow_mut();
        mirror.session.id = Some(snapshot.id.clone());
        *self.selector.borrow_mut() = (!snapshot.provider.is_empty())
            .then(|| format!("{}/{}", snapshot.provider, snapshot.model_id));
        mirror.thinking = ThinkingRow {
            reasoning: snapshot.reasoning,
            level: snapshot.thinking.clone(),
            cache_notes: BTreeMap::new(),
        };
        mirror.context_window = snapshot.context_window;
        mirror.messages = snapshot.messages.clone();
        mirror.window = snapshot.window;
        // A daemon that does not name `attachQueue` sends no queue to store.
        let named = self
            .capabilities
            .borrow()
            .as_ref()
            .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::ATTACH_QUEUE));
        mirror.queued = named.then(|| (snapshot.steers.clone(), snapshot.follow_ups.clone()));
        // The live broadcast of this outcome may have been dropped; the snapshot carries it so the card finishes.
        if let Some(outcome) = &snapshot.btw_last {
            self.send_btw(outcome.clone());
        }
    }
    /// Adopt the session and generation a snapshot reports, so every later status is read
    /// against the copy the mirror was built from, and note a turn the snapshot found running.
    pub(super) fn adopt_attached(&self, snapshot: &SessionSnapshot) {
        // What a `!` run parked carries no session id: it belongs to the session being left.
        if self.attached.borrow().session.as_deref() != Some(snapshot.id.as_str()) {
            self.parked.borrow_mut().clear();
        }
        *self.attached.borrow_mut() = Attached {
            session: Some(snapshot.id.clone()),
            generation: snapshot.status.generation,
        };
        self.joined_mid_turn.set(snapshot.status.turn.is_some());
    }
    /// Whether a status names a session or a generation this client did not adopt, which is the
    /// daemon's signal that the conversation moved under it.
    pub(super) fn reset(&self, session: &str, generation: u64) -> bool {
        let attached = self.attached.borrow();
        attached.session.as_deref() != Some(session) || attached.generation != generation
    }
    /// Reattach to the session a status named and refetch the mirror, so this client follows the
    /// conversation the daemon moved it to instead of applying events to a stale copy.
    /// `reattach` for a pick that must not leave the chat cut: a cut connection is rejoined inline, as before.
    pub async fn reattach_rejoining(&self, session: &str) -> Result<()> {
        if self.cut() {
            self.take_over();
            return self.rejoin().await;
        }
        self.reattach(session).await
    }
    /// Refetches the session a resync named and reports whether the refetched snapshot shows a turn
    /// in flight. The attach snapshot's `status.turn` is what `adopt_attached` stores in
    /// `joined_mid_turn`, so a `false` here means the turn already finished while the queue was full.
    /// The messages the dropped events missed are then replayed to the chat from the refreshed snapshot.
    pub(super) async fn resync(&self, session: &str) -> Result<bool> {
        // A cut stream may have lost the end of a repeated message.
        self.replayed.set(None);
        self.reattach_rejoining(session).await?;
        // The reattach refreshed the mirror in the small attach window; read the full mirror so a turn
        // with many tool calls keeps every message the dropped events may have missed.
        self.refresh().await?;
        // Events the daemon sent after the resync marker may already be in the snapshot this refetched
        // while they sat queued here; the refreshed mirror holds them, so the next broadcasts skip them
        // rather than drawing those messages a second time.
        self.replayed.set(Some(false));
        Ok(self.joined_mid_turn.get())
    }
    pub async fn reattach(&self, session: &str) -> Result<()> {
        if self.cut() {
            return Err(anyhow!(super::redial::DAEMON_DOWN));
        }
        // A pick takes the chat even while a busy rejoin is still retrying (the link reads Reconnecting, not cut).
        self.take_over();
        let snapshot = match self
            .host()?
            .call(Op::Attach(commands::attach::Attach {
                session: session.to_owned(),
                build: self.build.map(str::to_owned),
                max_bytes: self.attach_window(), interactive: true, print: false,
            }))
            .await?
        {
            frank_rpc::protocol::ServerMsg::Attached { session, warnings, .. } => {
                for warning in warnings {
                    self.forward_warning(warning);
                }
                *session
            }
            other => return Err(reply_error(other)),
        };
        self.adopt(&snapshot);
        self.adopt_attached(&snapshot);
        self.hand_queued();
        self.refresh_with_window().await
    }
    /// Whether the daemon gives a session out and takes one in (`session_carry`).
    fn serves_carry(&self) -> bool {
        self.capabilities
            .borrow()
            .as_ref()
            .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::SESSION_CARRY))
    }
    /// Reads the session this chat is on, to continue it on another machine. Changes nothing, and is
    /// refused while the session works.
    async fn pack(&self) -> Result<Carried> {
        if !self.serves_carry() {
            return Err(anyhow!(
                "the daemon this chat is on runs an older build that cannot give a chat's history out; restart it with this build"
            ));
        }
        let data = self.rpc(RpcCommand::SessionLines(SessionLines {})).await?;
        Ok(Carried {
            saved: serde_json::from_value(data)?,
            model: self.selector.borrow().clone(),
        })
    }
    /// Opens `carried` on the daemon just dialed. `keep` holds the launch flags that daemon gets.
    async fn unpack(&self, machine: &str, carried: Carried, keep: OpenRequest) -> Result<SessionSnapshot> {
        if !self.serves_carry() {
            return Err(anyhow!(
                "{machine} runs an older build that cannot take a chat's history in; update it, the chat stays where it was"
            ));
        }
        let file = carried.saved.file;
        let request = OpenRequest {
            target: Target::Carry {
                lines: carried.saved.lines,
                state: carried.saved.state,
            },
            model: carried.model,
            ..keep
        };
        self.open(request, None).await.map_err(|error| {
            match error.downcast_ref::<ClientError>() {
                Some(ClientError::Daemon { message, .. }) => anyhow!(
                    "{machine} did not take the chat: {message}; the chat stays where it was, in {}",
                    file.display()
                ),
                _ => error,
            }
        })
    }
    /// After a move that was not made, the chat goes back on the daemon it never left, so the next
    /// message is taken. When that daemon does not answer in time, the background redial goes on.
    async fn stay(&self) {
        self.link.set(Link::Down);
        let back = tokio::time::timeout(self.local.reattach_wait, self.rejoin()).await;
        if !matches!(back, Ok(Ok(()))) {
            self.link.set(Link::Down);
        }
    }
    /// Ask the local key holder even when the chat is currently attached to another peer.
    pub async fn ship_relays(&self, machine: &str, wait: Duration, require_model: bool) -> Result<()> {
        tokio::time::timeout(wait, async {
            let mut client = frank_rpc::client::UnixClient::connect(&self.socket).await.map_err(daemon_down)?;
            let hello = client.hello().await?;
            if !hello.capabilities.has(frank_rpc::protocol::SHIP_RELAYS) {
                return Err(anyhow!("the local daemon cannot send relay rows; restart it with this build"));
            }
            let op = Op::ShipRelays(commands::ship_relays::ShipRelays {
                machine: machine.to_owned(),
                model: if require_model && self.has_conversation() {
                    self.selector.borrow().clone()
                } else {
                    None
                },
            });
            match client.call(op).await? {
                frank_rpc::protocol::ServerMsg::Ok { .. } => Ok(()),
                other => Err(anyhow!("expected an ok reply for relay rows, got {other:?}")),
            }
        })
        .await
        .map_err(|_| anyhow!("the local daemon did not answer within {wait:?}"))?
    }
    /// Moves this chat to the peer machine's daemon answering TCP at `addr`. A chat with messages goes
    /// on there as the same session; an empty chat, or any chat with `own`, opens the session that
    /// daemon holds for this cwd (its newest, or a new one). The caller checked the peer's
    /// reachability, token and build first. When the peer never takes the session, the state rolls
    /// back so the chat stays where it was; when the peer has taken it, the state points at the peer
    /// and `home` keeps the session `/attach local` returns to.
    pub async fn attach_peer(&self, name: &str, addr: &str, token: &str, own: bool) -> Result<Moved> {
        // Read before anything is dialed: a refusal here leaves the connection as it is.
        let carried = match !own && self.has_conversation() {
            true => Some(self.pack().await?),
            false => None,
        };
        let wanted = carried.as_ref().and_then(|carried| carried.model.clone());
        self.take_over();
        let previous = self.peer.borrow().clone();
        let previous_daemon = self.daemon.borrow().clone();
        let leaving_home = previous.is_none();
        if leaving_home {
            *self.home.borrow_mut() = self.attached.borrow().session.clone();
        }
        *self.peer.borrow_mut() = Some(Peer {
            name: name.to_owned(),
            addr: addr.to_owned(),
            token: token.to_owned(),
        });
        let opened = std::cell::Cell::new(false);
        let result = async {
            self.dial().await?;
            self.handshake().await?;
            let base = self
                .launch
                .clone()
                .ok_or_else(|| anyhow!("no launch request to open a session on the peer with"))?;
            let request = OpenRequest {
                cwd: std::env::current_dir()?,
                target: Target::Continue,
                // The launch flags that name this machine's session and catalog do not travel:
                // the peer opens the session it holds for this cwd, on its own defaults.
                session_dir: None,
                session_id: None,
                no_session: false,
                model: None,
                name: None,
                enabled_models: None,
                build: self.build.map(str::to_owned),
                max_bytes: None,
                trust: self.trust_override,
                profile: frank_settings::profile_override(),
                ..base
            };
            let snapshot = match carried {
                Some(carried) => self.unpack(name, carried, request).await?,
                None => self.open(request, None).await?,
            };
            opened.set(true);
            self.adopt(&snapshot);
            self.adopt_attached(&snapshot);
            self.set_attached();
            self.refresh_with_window().await
        }
        .await;
        if let Err(error) = result {
            if !opened.get() {
                // The peer never took the session, so the chat stays where it was and reattaches the
                // session it still holds. The daemon id is restored with the rest, or the rejoin
                // would compare two different daemons and cry restart.
                *self.peer.borrow_mut() = previous;
                *self.daemon.borrow_mut() = previous_daemon;
                if leaving_home {
                    *self.home.borrow_mut() = None;
                }
                self.stay().await;
            } else {
                self.link.set(Link::Down);
            }
            return Err(error);
        }
        Ok(Moved {
            model: self.changed_model(wanted),
            left: None,
        })
    }
    /// The `wanted` model and the one the chat runs on now, when they are not the same.
    fn changed_model(&self, wanted: Option<String>) -> Option<(String, String)> {
        let now = self.selector.borrow().clone();
        wanted.zip(now).filter(|(wanted, now)| wanted != now)
    }
    /// Returns this chat to the local daemon and the session it left when it attached to a peer. When
    /// the chat on the peer is that same session, its new messages come home with it, unless `own`
    /// asks for the session as it was left. Until the home session is attached again, the state keeps
    /// pointing at the peer, so a failed return never loses the way back.
    pub async fn attach_home(&self, own: bool) -> Result<Moved> {
        let session = self.home.borrow().clone().ok_or_else(|| {
            anyhow!("this chat has no local session to return to")
        })?;
        let there = self.attached.borrow().session.clone().filter(|_| self.has_conversation());
        let carried = match !own && there.as_deref() == Some(session.as_str()) {
            true => Some(self.pack().await.map_err(|error| {
                anyhow!("{error:#}; `/attach local own` returns without the messages written there")
            })?),
            false => None,
        };
        let left = there.filter(|_| carried.is_none());
        let wanted = carried.as_ref().and_then(|carried| carried.model.clone());
        self.take_over();
        let previous = self.peer.borrow().clone();
        let previous_daemon = self.daemon.borrow().clone();
        *self.peer.borrow_mut() = None;
        let joined_home = std::cell::Cell::new(false);
        let result = async {
            self.dial().await?;
            self.handshake().await?;
            let snapshot = match carried {
                Some(carried) => {
                    let base = self
                        .launch
                        .clone()
                        .ok_or_else(|| anyhow!("no launch request to open the local session with"))?;
                    let keep = OpenRequest {
                        cwd: std::env::current_dir()?,
                        session_id: None,
                        no_session: false,
                        name: None,
                        build: self.build.map(str::to_owned),
                        max_bytes: None,
                        trust: self.trust_override,
                        profile: frank_settings::profile_override(),
                        ..base
                    };
                    self.unpack("the local daemon", carried, keep).await?
                }
                None => match self
                    .host()?
                    .call(Op::Attach(commands::attach::Attach {
                        session: session.clone(),
                        build: self.build.map(str::to_owned),
                        max_bytes: self.attach_window(), interactive: true, print: false,
                    }))
                    .await?
                {
                    frank_rpc::protocol::ServerMsg::Attached { session, warnings, .. } => {
                        for warning in warnings {
                            self.forward_warning(warning);
                        }
                        *session
                    }
                    other => return Err(reply_error(other)),
                },
            };
            joined_home.set(true);
            self.adopt(&snapshot);
            self.adopt_attached(&snapshot);
            self.set_attached();
            self.hand_queued();
            self.refresh_with_window().await
        }
        .await;
        match result {
            Ok(()) => {
                *self.home.borrow_mut() = None;
                Ok(Moved {
                    model: self.changed_model(wanted),
                    left,
                })
            }
            Err(error) => {
                if joined_home.get() {
                    // The chat holds its home session again; only the refresh failed.
                    *self.home.borrow_mut() = None;
                } else {
                    // The local daemon never took the session, so the chat stays on the peer and
                    // reattaches the session it still holds. The daemon id is restored with the
                    // peer, or the rejoin would cry restart.
                    *self.peer.borrow_mut() = previous;
                    *self.daemon.borrow_mut() = previous_daemon;
                    self.stay().await;
                }
                Err(error)
            }
        }
    }
    /// The link is attached: the outage that a rejoin tracked is over, so its wait and its warning start fresh next time.
    fn set_attached(&self) {
        self.link.set(Link::Attached);
        self.outage_started.set(None);
        self.warned_outage.set(false);
    }
    /// Hands the queue a reattach stored to the chat's queue sink now. A reattach draws no chat, so
    /// a stored queue would wait for a later draw and re-adopt steers the turn has already taken.
    fn hand_queued(&self) {
        if let Some((steers, follow_ups)) = self.take_queued() {
            self.send_queue(QueuedMessages { steers, follow_ups });
        }
    }
    pub(super) async fn ensure_attached(&self) -> Result<()> {
        if matches!(self.turns, Turns::Outside(_)) { return Ok(()); }
        if self.cut() {
            Err(anyhow!(super::redial::DAEMON_DOWN))
        } else {
            Ok(())
        }
    }
    /// A refresh that survives the daemon exiting right after it ended the turn: a drained daemon
    /// leaves the moment its last turn settles, which can be before this client's refresh lands.
    pub(super) async fn refresh_settled(&self) -> Result<()> {
        match self.refresh().await {
            Err(error) if connection_cut(&error) => {
                self.take_over();
                self.rejoin().await
            }
            settled => settled,
        }
    }
    /// The connection closed because the daemon stopped, crashed or was replaced. Dials the same
    /// socket until a daemon answers, starting one through the launch path when `daemon.autoStart`
    /// is on and nothing answers, then attaches to the session again and refetches the mirror. The
    /// session is on disk, so the daemon that answers opens it from its file.
    ///
    /// Past `reattach_wait` the link is `Down` and one warning says the chat is reconnecting; the
    /// dial goes on, with a pause that doubles up to `REDIAL_CAP`, until a daemon answers. The chat
    /// stays up throughout; a refusal from the same daemon is retried until `reattach_wait` has
    /// passed, then ends the rejoin with an error. A refusal from a replacement daemon (its pid
    /// differs from the one before the outage) ends the rejoin at once.
    ///
    /// A start this client cannot make (no `frank-daemon` found) is retried
    /// like any other miss: a daemon that re-execs onto a new binary leaves no socket for about
    /// 60 ms, and the first dial lands in that gap before the new image, which serves this client,
    /// answers.
    pub async fn rejoin(&self) -> Result<()> {
        self.rejoin_from(self.takeovers.get()).await
    }
    /// `rejoin` for a rejoin started at takeover count `takeover`: when another attach has taken the chat since, it stops.
    pub(super) async fn rejoin_from(&self, takeover: u64) -> Result<()> {
        let session =
            self.attached.borrow().session.clone().ok_or_else(|| {
                anyhow!("the daemon closed the connection before a session was open")
            })?;
        let before = self.daemon.borrow().clone();
        self.link.set(Link::Reconnecting);
        let wait = self.local.reattach_wait;
        let mut pause = REATTACH_POLL;
        let outage_start = || {
            self.outage_started.get().unwrap_or_else(|| {
                let now = Instant::now();
                self.outage_started.set(Some(now));
                now
            })
        };
        let mut joined = loop {
            match self.try_rejoin(&session, takeover).await {
                Ok(()) => break Ok(()),
                Err(Miss::Superseded) => return Ok(()),
                Err(Miss::Answer(error)) => {
                    // A daemon that answers with a refusal may be mid-start; retry until the window
                    // ends, unless a replacement daemon answered: its refusal ends the rejoin now.
                    let replaced = match (&before, &*self.daemon.borrow()) {
                        (Some(old), Some(new)) => old.pid != new.pid,
                        _ => false,
                    };
                    if replaced || outage_start().elapsed() >= wait {
                        break Err(error);
                    }
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(REDIAL_CAP);
                }
                Err(Miss::Lost(error)) => {
                    let started = outage_start();
                    if !self.warned_outage.get() && started.elapsed() >= wait {
                        self.warned_outage.set(true);
                        self.link.set(Link::Down);
                        let hint = match &self.relaunch {
                            Some(relaunch) if !relaunch.auto_start => {
                                "; daemon.autoStart is off, so start it with `/daemon start`"
                            }
                            _ => "",
                        };
                        self.send_warning(format!(
                            "the daemon has not answered within {wait:?} ({error:#}); the chat is reconnecting{hint}"
                        ));
                    }
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(REDIAL_CAP);
                }
            }
        };
        // A daemon process other than the one this chat was cut from answered: say which, and
        // name what became of the session.
        let replaced = match (&before, &*self.daemon.borrow()) {
            (Some(old), Some(new)) if old.pid != new.pid => Some((old.pid, new.pid)),
            _ => None,
        };
        let resumed = joined.is_ok();
        if let (Err(error), Some((old, new))) = (&joined, replaced) {
            self.send_warning(format!(
                "daemon pid {old} was replaced by pid {new}, which did not resume session {session}: {error:#}"
            ));
            joined = Ok(());
        }
        if let Err(error) = joined {
            self.outage_started.set(None);
            self.link.set(Link::Down);
            return Err(error);
        }
        self.set_attached();
        if let (true, Some((old, new))) = (resumed, replaced) {
            self.send_warning(format!(
                "daemon pid {old} was replaced by pid {new}; resumed session {session}"
            ));
        }
        self.hand_queued();
        let note = self
            .relaunch
            .as_ref()
            .and_then(|relaunch| relaunch.runtime.read_change_note(relaunch.paths.dir()));
        let already = self.shown_change_note.borrow().clone();
        let fresh = note.filter(|line| already.as_deref() != Some(line.as_str()));
        if let Some(line) = &fresh {
            *self.shown_change_note.borrow_mut() = Some(line.clone());
        }
        let restarted = daemon_restarted(&before, &self.daemon.borrow());
        let running = self.joined_mid_turn.get();
        let mut rejoined = self.rejoined.borrow_mut();
        // A rejoin the chat has not drawn yet keeps its notices: a second cut before the draw adds to them.
        *rejoined = Some(match rejoined.take() {
            Some(earlier) => Rejoin {
                note: earlier.note.or(fresh),
                restarted: earlier.restarted || restarted,
                stopped: earlier.stopped,
                running,
            },
            None => Rejoin {
                note: fresh,
                restarted,
                stopped: false,
                running,
            },
        });
        Ok(())
    }
    /// Takes what the last rejoin left for the chat to draw, `None` when no rejoin ran since the last take.
    pub fn take_rejoined(&self) -> Option<Rejoin> {
        self.rejoined.borrow_mut().take()
    }
    /// One attempt to dial, handshake and reattach. A lost connection is `Lost` and retried; a
    /// refusal, or a record the client cannot read, is `Answer` and is retried the same way until
    /// `reattach_wait` has passed, then ends the rejoin with that error.
    async fn try_rejoin(&self, session: &str, takeover: u64) -> Result<(), Miss> {
        if self.takeovers.get() != takeover {
            return Err(Miss::Superseded);
        }
        self.dial().await.map_err(Miss::Lost)?;
        self.handshake().await.map_err(Miss::of)?;
        let snapshot = match self
            .host()
            .map_err(Miss::of)?
            .call(Op::Attach(commands::attach::Attach {
                session: session.to_owned(),
                build: self.build.map(str::to_owned),
                max_bytes: self.attach_window(), interactive: true, print: false,
            }))
            .await
            .map_err(|error| Miss::of(daemon_down(error)))?
        {
            frank_rpc::protocol::ServerMsg::Attached { session, warnings, .. } => {
                for warning in warnings {
                    self.forward_warning(warning);
                }
                *session
            }
            other => return Err(Miss::of(reply_error(other))),
        };
        if self.takeovers.get() != takeover {
            return Err(Miss::Superseded);
        }
        self.adopt(&snapshot);
        self.adopt_attached(&snapshot);
        // A daemon reloaded onto a newer build leaves this chat on its old one when reloadBinary is
        // off, so a rejoin that finds the daemon on another sha runs the build refresh. The status the
        // handshake read is the daemon this connection reached; no status known leaves the attach as it is.
        if let Some(build) = self.build
            && self
                .daemon
                .borrow()
                .as_ref()
                .is_some_and(|daemon| daemon.build != build)
        {
            self.send_build_refresh();
        }
        self.refresh_with_window().await.map_err(Miss::of)
    }
    /// Dials a fresh connection and opens a new empty session on it, for a chat whose session can
    /// no longer be read (its mirror is over the record cap, so the connection closed under it).
    /// The launch request is kept, so the new session keeps the launch flags and the current model,
    /// as `/new` does; only the target and the name are the new session's own.
    pub(super) async fn open_fresh(&self) -> Result<()> {
        self.take_over();
        let launch = self
            .launch
            .clone()
            .ok_or_else(|| anyhow!("no launch request to open a fresh session with"))?;
        self.dial().await?;
        self.handshake().await?;
        let model = if self.chain().is_some() {
            launch.model.clone()
        } else {
            self.selector
                .borrow()
                .clone()
                .or_else(|| launch.model.clone())
        };
        let snapshot = self
            .open(
                OpenRequest {
                    cwd: std::env::current_dir()?,
                    target: Target::New,
                    model,
                    name: None,
                    build: self.build.map(str::to_owned),
                    max_bytes: None,
                    trust: self.trust_override,
                    profile: frank_settings::profile_override(),
                    ..launch
                },
                None,
            )
            .await?;
        self.adopt(&snapshot);
        self.adopt_attached(&snapshot);
        self.set_attached();
        self.refresh_with_window().await
    }
    /// `search` and `preview` are the picker's read jobs. An outside chat's jobs each hold a borrow of
    /// the in-process session, so it takes them; a daemon chat leaves them running.
    pub fn begin_switch(
        &self,
        target: &str,
        search: &mut Option<tokio::task::JoinHandle<Result<super::SessionSearchReply>>>,
        preview: &mut Option<(String, tokio::task::JoinHandle<Result<super::SessionPreviewReply>>)>,
    ) -> Result<SwitchJob> {
        if let Turns::Outside(session) = &self.turns {
            let session = std::rc::Rc::clone(session);
            let target = target.to_owned();
            let mirror = self.mirror_command();
            let search = search.take();
            let preview = preview.take().map(|(_, job)| job);
            if let Some(job) = &search {
                job.abort();
            }
            if let Some(job) = &preview {
                job.abort();
            }
            return Ok(SwitchJob(tokio::task::spawn_local(async move {
                // An aborted job drops its future, and the borrow in it, before its handle resolves.
                if let Some(job) = search {
                    let _ = job.await;
                }
                if let Some(job) = preview {
                    let _ = job.await;
                }
                let mut held = session.try_borrow_mut().map_err(|_| anyhow!("a turn or command is running: a switch needs an idle session"))?;
                held.switch_session(&target).await?;
                let mirror = held.read(mirror).await.and_then(|value| {
                    serde_json::from_value(value)
                        .map(Box::new)
                        .map_err(|error| anyhow!("reading the session mirror: {error}"))
                });
                Ok(Switched { mirror, session: None })
            })));
        }
        let caller = self.caller()?; let switch = serde_json::to_string(&RpcCommand::SwitchSession(SwitchSession { session: target.to_owned(), resolve_only: true }))?;
        // The pick attaches a session, so its first mirror asks for the attach window.
        self.next_mirror_budget.set(self.attach_window());
        let mirror = self.mirror_line()?;
        Ok(SwitchJob(tokio::spawn(async move {
            let data = call_rpc(&caller, "switch_session", switch).await?;
            // A file the daemon already runs is that session, and the reply names it.
            let session = data
                .get("session")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let mirror = call_rpc(&caller, "mirror", mirror).await.and_then(|value| {
                serde_json::from_value(value)
                    .map(Box::new)
                    .map_err(|error| anyhow!("reading the session mirror: {error}"))
            });
            Ok(Switched { mirror, session })
        })))
    }
    /// Installs the mirror a pick's task answered with. Synchronous and cheap: the frame after the
    /// pick draws the new session, and the decode happened on the task. Answers the session the
    /// caller must join instead, when the daemon runs that session under an id this client did not
    /// adopt; that attach fetches its own mirror, so the one the task read is not used.
    pub fn finish_switch(&self, switched: Switched) -> Result<Option<String>> {
        let Switched { mirror, session } = switched;
        if let Some(session) = session
            && self.attached.borrow().session.as_deref() != Some(session.as_str())
        {
            return Ok(Some(session));
        }
        *self.mirror.borrow_mut() = *mirror?;
        self.mirror.borrow_mut().received = Some(Instant::now());
        self.replayed.set(Some(false));
        Ok(None)
    }
}

/// The longest pause between two dials while a rejoin waits for a daemon to answer.
const REDIAL_CAP: Duration = Duration::from_secs(5);

/// Whether a rejoin reached another daemon process than the one the chat had: another pid or build, or the same
/// pid started again. A daemon that re-execs in place keeps its pid and build, so its start stamp is what moved:
/// `started_unix_ms` is captured once at process start and changes on every start. A slower reply moves only the
/// client's clock between the two reads, not the daemon's start stamp, so a latency gap is not evidence of a
/// restart. An unknown daemon on either side, or a start stamp an older daemon omitted (0), is not called a
/// restart.
fn daemon_restarted(before: &Option<DaemonId>, after: &Option<DaemonId>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => {
            before.pid != after.pid
                || before.build != after.build
                || (before.started_unix_ms != 0
                    && after.started_unix_ms != 0
                    && before.started_unix_ms != after.started_unix_ms)
        }
        _ => false,
    }
}
