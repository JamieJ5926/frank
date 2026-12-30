//! Dial, handshake, the rpc pipe, and whether the link to the daemon is cut.
use frank_settings::daemon::DaemonSettings;
use frank_settings::rpc::RpcSettings;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Duration;

use crate::daemon_target::{OpenPhase, StartPhase};
use frank_session::session::ForkCopyGuard;
use anyhow::{Result, anyhow, bail};
use frank_settings::Settings;
use frank_tools_lanes::host::AskSender;
use frank_rpc::client::ClientError;
use frank_rpc::commands::{
    self,
    entries::{Op, RpcCommand},
    open::OpenRequest,
};
use frank_rpc::host::Host;
use frank_rpc::protocol::BtwOutcome;
use frank_rpc::protocol::Capabilities;
use frank_rpc::protocol::MirrorParts;
use frank_rpc::protocol::window_budget;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use super::{
    Attached, ChatInner, Connect, DaemonId, Link, Local, Mirror, QueuedMessages, Relaunch, Turns,
};

/// One command line on a connection, with the daemon's `data` when the command succeeded. Shared by
/// the chat's own calls and the task a pick runs on, so both read a reply the same way.
pub(super) async fn call_rpc(
    caller: &frank_rpc::host::Caller,
    name: &str,
    line: String,
) -> Result<Value> {
    let started = std::time::Instant::now();
    let called = caller
        .call(Op::Rpc(commands::rpc::Rpc { command: line }))
        .await;
    crate::rpc_wait::add_rpc_wait(name, started.elapsed().as_millis() as u64);
    rpc_reply(called?)
}

/// The `data` of an rpc reply, or the error it carries. The daemon's refusal is its message alone.
fn rpc_reply(reply: frank_rpc::protocol::ServerMsg) -> Result<Value> {
    match reply {
        frank_rpc::protocol::ServerMsg::Rpc { response, .. } => {
            if response.success {
                Ok(response.data.unwrap_or(Value::Null))
            } else {
                Err(anyhow!(
                    "{}",
                    response
                        .error
                        .unwrap_or_else(|| "the command failed".to_owned())
                ))
            }
        }
        frank_rpc::protocol::ServerMsg::Error { message, .. } => bail!("{message}"),
        other => bail!("expected an rpc reply, got {other:?}"),
    }
}

impl super::Link {
    /// The footer text for a link that is not attached.
    pub fn label(self) -> Option<String> {
        match self {
            Self::Attached => None,
            Self::Reconnecting => Some("daemon reconnecting".to_owned()),
            Self::Down => Some("daemon down".to_owned()),
        }
    }
}

impl super::Local {
    /// The settings the chat reads: the same files the daemon reads, resolved in the client.
    pub fn of(settings: &Settings, chars_per_token: u64, builtin: Vec<&'static str>) -> Self {
        Self {
            panel: settings.get::<frank_settings::panel::PanelSettings>().clone(),
            reload: settings.reload(),
            branch_summary: settings
                .get::<frank_settings::session::BranchSummarySettings>()
                .clone(),
            chars_per_token,
            builtin,
            reattach_wait: settings.get::<DaemonSettings>().reattach_wait(),
            attach_retry: settings.get::<DaemonSettings>().attach_retry(),
            open_wait: Duration::from_millis(settings.get::<DaemonSettings>().start_timeout_ms),
            attach_max_bytes: settings.get::<RpcSettings>().attach_max_bytes,
            subscriber_queue_depth: settings.get::<DaemonSettings>().subscriber_queue_depth,
            redial_pause: Duration::from_millis(settings.get::<DaemonSettings>().redial_pause_ms),
            redial_cap: Duration::from_millis(settings.get::<DaemonSettings>().redial_max_pause_ms),
        }
    }
}

impl super::ChatInner {
    /// A chat with no turns yet. `connect_outside` replaces `turns` with the outside session it was given.
    pub(super) fn unattached(
        host: Option<Host>,
        socket: PathBuf,
        local: Local,
        trust_override: Option<bool>,
    ) -> Self {
        let (answered_tx, answered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (feed_tx, feed_none) = tokio::sync::watch::channel(None);
        drop(feed_tx);
        Self {
            host: host.map_or_else(OnceCell::new, OnceCell::from),
            feed_none,
            turns: Turns::Daemon,
            outside_sends: Cell::new(0),
            picker_reads: RefCell::new(Vec::new()),
            socket,
            link: Cell::new(Link::Attached),
            redialing: Cell::new(false),
            takeovers: Cell::new(0),
            relaunch: None,
            peer: RefCell::new(None),
            home: RefCell::new(None),
            daemon: RefCell::new(None),
            rejoined: RefCell::new(None),
            local,
            trust_override,
            mirror: RefCell::new(Mirror::default()),
            wants: Cell::new(MirrorParts::BASE),
            next_mirror_budget: Cell::new(None),
            attached: RefCell::new(Attached::default()),
            joined_mid_turn: Cell::new(false),
            warned_outage: Cell::new(false),
            outage_started: Cell::new(None),
            warnings: RefCell::new(Vec::new()),
            warning_sink: RefCell::new(None),
            shown_change_note: RefCell::new(None),
            selector: RefCell::new(None),
            next_submission: RefCell::new(0),
            landed: RefCell::new(Vec::new()),
            parked: RefCell::new(VecDeque::new()),
            replayed: Cell::new(None),
            ask_sink: RefCell::new(None),
            open_asks: RefCell::new(HashMap::new()),
            btw_sink: RefCell::new(None),
            queue_sink: RefCell::new(None),
            build_sink: RefCell::new(None),
            look_sink: RefCell::new(None),
            build: None,
            launch: None,
            capabilities: RefCell::new(None),
            daemon_minor: Cell::new(0),
            process_list: Cell::new(false),
            viewed: RefCell::default(),
            reply_chars: Cell::new(0),
            answered_tx,
            answered_rx: tokio::sync::Mutex::new(answered_rx),
        }
    }
    /// Sets the running build's sha, which `attach` sends so the daemon knows the build this chat runs.
    pub fn with_build(mut self: super::RemoteChat, sha: &'static str) -> super::RemoteChat {
        super::redial::fresh(&mut self).build = Some(sha);
        self
    }
    /// Lets a chat that loses its daemon start another through the launch path.
    pub fn with_relaunch(mut self: super::RemoteChat, relaunch: Relaunch) -> super::RemoteChat {
        super::redial::fresh(&mut self).relaunch = Some(relaunch);
        self
    }
    /// Opens or attaches the session `connect` names on the daemon, and fills the mirror. `copy` is
    /// the fork copy the open names, which the open marks as the daemon's once it is written.
    pub async fn connect(
        connect: Connect,
        local: Local,
        trust_override: Option<bool>,
        copy: Option<&ForkCopyGuard>,
        phase: Option<&StartPhase>,
    ) -> Result<super::RemoteChat> {
        Self::connect_as(connect, local, trust_override, false, copy, phase).await
    }
    /// `connect` for a client that runs one command and leaves: the handshake says it is headless.
    pub async fn connect_headless(
        connect: Connect,
        local: Local,
        trust_override: Option<bool>,
    ) -> Result<super::RemoteChat> {
        Self::connect_as(connect, local, trust_override, true, None, None).await
    }
    async fn connect_as(
        connect: Connect,
        local: Local,
        trust_override: Option<bool>,
        headless: bool,
        copy: Option<&ForkCopyGuard>,
        phase: Option<&StartPhase>,
    ) -> Result<super::RemoteChat> {
        let host = Host::connect(&connect.socket, local.subscriber_queue_depth)
            .await
            .map_err(|error| anyhow::Error::new(NotOpened(daemon_down(error))))?;
        let mut chat = Self::unattached(Some(host), connect.socket, local, trust_override);
        chat.launch = Some(connect.open.clone());
        // One window for the retries after a cut, opened at the first cut. The first attempt is not
        // bounded, and a first mirror that runs long (a busy session) is not charged to the window.
        let mut deadline: Option<tokio::time::Instant> = None;
        // The open that the session is in force under: the launch request, or the fresh one a bad
        // record replaced it with. A cut after either is retried with this request.
        let mut in_force = connect.open.clone();
        let mut pass = Pass::First;
        // The old model a fresh session keeps, once a bad record started one; its warning is shown
        // once, on the first open made under the fresh request, a retried one included.
        let mut fresh_model: Option<Option<String>> = None;
        let mut fresh_warned = false;
        let mut cut_seen = false;
        let mut reconnected = false;
        let mut last_cut: Option<anyhow::Error> = None;
        // The window a busy refusal of the open waits in, opened at the first refusal, and whether the
        // chat has said so yet.
        let mut busy_until: Option<tokio::time::Instant> = None;
        let mut busy_warned = false;
        // The window a call of the start that times out is retried in, opened at the first such miss,
        // and whether the chat has said so yet.
        let mut slow_until: Option<tokio::time::Instant> = None;
        let mut slow_warned = false;
        loop {
            let attempt = async {
                // Only the hello, the subscribe and the open are bounded by the deadline. The first
                // mirror has its own busy window (`daemon.attachRetrySecs`), which a pass must not cut short.
                let opened = chat.open_pass(&pass, &in_force, headless, copy);
                let snapshot = match (&pass, deadline) {
                    (Pass::Fresh | Pass::Retry, Some(at)) => tokio::time::timeout_at(at, opened)
                        .await
                        .map_err(|_| open_timeout(chat.local.open_wait, last_cut.as_ref()))??,
                    _ => opened.await?,
                };
                if let (Some(old_model), false) = (&fresh_model, fresh_warned) {
                    fresh_warned = true;
                    chat.warnings
                        .borrow_mut()
                        .push(fresh_warning(old_model.as_deref()));
                }
                if cut_seen && !reconnected {
                    reconnected = true;
                    chat.warnings.borrow_mut().push(
                        "reconnecting to the daemon: it restarted while the chat opened its session"
                            .to_owned(),
                    );
                }
                chat.adopt(&snapshot);
                chat.adopt_attached(&snapshot);
                let mirror = refresh_on_attach(&chat).await;
                Ok::<_, anyhow::Error>((snapshot, mirror))
            };
            let attempted = match &pass {
                Pass::First => attempt.await,
                Pass::Reopen { .. } => {
                    // A busy refusal answers at once, so the pause between tries is the only wait. It is
                    // not cut short by the cut window, which bounds the hello, the subscribe and the open.
                    tokio::time::sleep(RESTART_RETRY_PAUSE).await;
                    attempt.await
                }
                Pass::Fresh | Pass::Retry => {
                    if let Some(at) = deadline {
                        // A retry waits one poll before it dials again, so a daemon that opens and
                        // cuts at once cannot spin the loop.
                        if matches!(pass, Pass::Retry) {
                            tokio::time::sleep_until(
                                at.min(
                                    tokio::time::Instant::now() + frank_rpc::host::REATTACH_POLL,
                                ),
                            )
                            .await;
                        }
                        if tokio::time::Instant::now() >= at {
                            return Err(open_timeout(chat.local.open_wait, last_cut.as_ref()));
                        }
                    }
                    attempt.await
                }
            };
            // The one place an error of this pass is classified. A mirror error comes with the
            // snapshot of its open, whose model a fresh session keeps; an open error has none.
            let (error, old_model, mirror) = match attempted {
                Ok((_, Ok(()))) => break,
                Ok((snapshot, Err(error))) => (
                    error,
                    (!snapshot.provider.is_empty() && !snapshot.chain)
                        .then(|| format!("{}/{}", snapshot.provider, snapshot.model_id)),
                    true,
                ),
                Err(error) => (error, None, false),
            };
            if !headless && fresh_model.is_none() && is_bad_record_error(&error) {
                in_force = fresh_request(&connect.open, old_model.clone());
                fresh_model = Some(old_model);
                pass = Pass::Fresh;
            } else if !mirror
                && error.to_string().starts_with(SESSION_BUSY)
                && tokio::time::Instant::now()
                    < *busy_until.get_or_insert_with(|| {
                        tokio::time::Instant::now() + chat.local.attach_retry
                    })
            {
                if !busy_warned {
                    chat.warnings.borrow_mut().push(BUSY_NOTE.to_owned());
                    busy_warned = true;
                }
                pass = Pass::Reopen {
                    first: matches!(pass, Pass::First | Pass::Reopen { first: true }),
                };
            } else if !mirror
                && (matches!(pass, Pass::First | Pass::Reopen { first: true }) || slow_until.is_some())
                && call_timeout(&error)
                && tokio::time::Instant::now()
                    < *slow_until.get_or_insert_with(|| {
                        tokio::time::Instant::now() + chat.local.attach_retry
                    })
            {
                if !slow_warned {
                    chat.warnings.borrow_mut().push(SLOW_NOTE.to_owned());
                    slow_warned = true;
                }
                if let Some(phase) = phase {
                    phase.set(OpenPhase::DaemonBusy);
                }
                // Every miss waits a pause before the retry, so a daemon that times out at once cannot spin the loop.
                tokio::time::sleep(chat.local.redial_pause).await;
                pass = Pass::Retry;
            } else if connection_cut(&error) {
                deadline.get_or_insert_with(|| tokio::time::Instant::now() + chat.local.open_wait);
                cut_seen = true;
                last_cut = Some(error);
                pass = Pass::Retry;
            } else if mirror {
                chat.link.set(Link::Down);
                chat.warnings.borrow_mut().push(format!("{error:#}"));
                break;
            } else if matches!(pass, Pass::First | Pass::Reopen { first: true })
                && (!copy.is_some_and(ForkCopyGuard::kept) || refused_open(&error))
            {
                // Only a failure before the open was written, or the daemon's refusal of it, leaves the
                // daemon without the session. Any other failure of the open may follow an applied one.
                return Err(anyhow::Error::new(NotOpened(error)));
            } else {
                return Err(error);
            }
        }
        Ok(std::rc::Rc::new(chat))
    }
    /// The open one pass makes: the first pass on the connection it has; a fresh pass dials and
    /// handshakes, then opens `in_force`; a retry rejoins the daemon (no autostart), then opens
    /// `in_force`.
    async fn open_pass(
        &self,
        pass: &Pass,
        in_force: &OpenRequest,
        headless: bool,
        copy: Option<&ForkCopyGuard>,
    ) -> Result<frank_rpc::protocol::SessionSnapshot> {
        match pass {
            Pass::First => {
                self.handshake_and_open(in_force.clone(), headless, copy)
                    .await
            }
            Pass::Fresh => {
                self.dial().await?;
                self.handshake_as(headless).await?;
                self.open(in_force.clone(), copy).await
            }
            Pass::Retry => {
                self.host()?.rejoin(&self.socket).await.map_err(daemon_down)?;
                self.handshake_and_open(in_force.clone(), headless, copy)
                    .await
            }
            Pass::Reopen { .. } => self.open(in_force.clone(), copy).await,
        }
    }

    /// The hello, the subscribe and the open, as one attempt; a cut in any of them is retried by `connect_as`.
    async fn handshake_and_open(
        &self,
        open: OpenRequest,
        headless: bool,
        copy: Option<&ForkCopyGuard>,
    ) -> Result<frank_rpc::protocol::SessionSnapshot> {
        self.handshake_as(headless).await?;
        self.open(open, copy).await
    }
    /// The latest daemon panel document, `None` until the first one arrives. The Agents tab draws
    /// its `agents` section, so an agent another chat owns shows here too.
    pub fn feed(&self) -> tokio::sync::watch::Ref<'_, frank_rpc::host::FeedDocument> {
        match self.host.get() {
            Some(host) => host.feed(),
            None => self.feed_none.borrow(),
        }
    }
    /// Sets the picker the daemon's asks go to. Without one, an ask is never answered and ends
    /// with its turn.
    pub fn set_ask_sink(&self, sink: AskSender) {
        *self.ask_sink.borrow_mut() = Some(sink);
    }
    /// Sets where a side question's end goes. Without one, the answer is dropped.
    pub fn set_btw_sink(&self, sink: UnboundedSender<BtwOutcome>) {
        *self.btw_sink.borrow_mut() = Some(sink);
    }
    /// Sets where another client's queue change goes. Without one, it is dropped.
    pub fn set_queue_sink(&self, sink: UnboundedSender<QueuedMessages>) {
        *self.queue_sink.borrow_mut() = Some(sink);
    }
    pub(super) fn send_queue(&self, queued: QueuedMessages) {
        if let Some(sink) = self.queue_sink.borrow().as_ref() {
            let _ = sink.send(queued);
        }
    }
    /// Sets where a daemon session-wide warning goes. Without one, the warning is dropped.
    pub fn set_warning_sink(&self, sink: UnboundedSender<String>) {
        *self.warning_sink.borrow_mut() = Some(sink);
    }
    pub(super) fn send_warning(&self, text: String) {
        if let Some(sink) = self.warning_sink.borrow().as_ref() {
            let _ = sink.send(text);
        }
    }
    /// Forwards a warning an attach reply carried: to the chat's warning sink when one is set,
    /// else kept for `take_warnings`, so the first open (before the screen wires its sink) still shows it.
    pub(super) fn forward_warning(&self, text: String) {
        if let Some(sink) = self.warning_sink.borrow().as_ref() {
            let _ = sink.send(text);
        } else {
            self.warnings.borrow_mut().push(text);
        }
    }
    /// Sets where the daemon's build refresh goes. Without one, the refresh is dropped.
    pub fn set_build_sink(&self, sink: UnboundedSender<()>) {
        *self.build_sink.borrow_mut() = Some(sink);
    }
    pub(super) fn send_build_refresh(&self) {
        if let Some(sink) = self.build_sink.borrow().as_ref() {
            let _ = sink.send(());
        }
    }
    /// Sets where the daemon's look-reload goes; a studio write reaches the chat here instead of at
    /// its next chat.lookPollMs tick.
    pub fn set_look_sink(&self, sink: UnboundedSender<()>) {
        *self.look_sink.borrow_mut() = Some(sink);
    }
    pub(super) fn send_look_reload(&self) {
        if let Some(sink) = self.look_sink.borrow().as_ref() {
            let _ = sink.send(());
        }
    }
    /// Hands one side question's end to the scene. `false` when nothing listens, which ends the
    /// question's card on the next draw instead.
    pub(super) fn send_btw(&self, outcome: BtwOutcome) {
        if let Some(sink) = self.btw_sink.borrow().as_ref() {
            let _ = sink.send(outcome);
        }
    }
    pub(super) async fn handshake(&self) -> Result<()> {
        self.handshake_as(false).await
    }
    /// Records the daemon this connection reached, from its status. A status that fails forgets the daemon
    /// the chat read before: the next rejoin has no daemon to compare with, so it names no restart.
    async fn record_daemon(&self) {
        let status = match self.caller() {
            Ok(caller) => caller.call(Op::Status(commands::status::Status {})).await,
            Err(_) => Err(ClientError::NotRunning),
        };
        *self.daemon.borrow_mut() = match status {
            Ok(frank_rpc::protocol::ServerMsg::DaemonStatus { status, .. }) => Some(DaemonId {
                pid: status.pid,
                build: status.build,
                started_unix_ms: status.started_unix_ms,
            }),
            _ => None,
        };
    }
    /// Says hello on this connection and keeps the minor the daemon names. The capabilities it names come
    /// back, `None` from an answer that is no hello.
    pub(super) async fn hello(&self, headless: bool) -> Result<Option<Capabilities>> {
        let token = self.peer.borrow().as_ref().map(|peer| peer.token.clone());
        let reply = self
            .host()?
            .call(Op::Hello(commands::hello::Hello {
                protocol: frank_rpc::protocol::PROTOCOL_VERSION,
                minor: frank_rpc::protocol::PROTOCOL_MINOR,
                machine: None,
                token,
                headless,
                observer: false,
                client_root: None,
            }))
            .await
            .map_err(daemon_down)?;
        let (minor, capabilities) = match reply {
            frank_rpc::protocol::ServerMsg::Hello {
                minor, capabilities, ..
            } => (minor, Some(capabilities)),
            _ => (0, None),
        };
        self.daemon_minor.set(minor);
        Ok(capabilities)
    }
    async fn handshake_as(&self, headless: bool) -> Result<()> {
        let patches = match self.hello(headless).await? {
            Some(capabilities) => {
                let patches = capabilities.has(frank_rpc::protocol::PANEL_PATCH);
                *self.capabilities.borrow_mut() = Some(capabilities);
                patches
            }
            None => false,
        };
        self.record_daemon().await;
        self.subscribe_feed(patches).await
    }
    /// The panel feed this chat wants now, asked for as the daemon on this connection takes it.
    fn feed_request(&self, patches: bool) -> commands::subscribe::Subscribe {
        commands::subscribe::Subscribe {
            patches,
            inbox_rows: patches,
            process_list: self.process_list.get(),
            viewed: Some(self.viewed.borrow().clone()),
            reply_chars: self.reply_chars.get(),
        }
        .for_minor(self.daemon_minor.get())
    }
    /// Subscribes this connection to the panel feed; a fresh connection has none.
    pub(super) async fn subscribe_feed(&self, patches: bool) -> Result<()> {
        let request = self.feed_request(patches);
        match self.host()?.call(Op::Subscribe(request)).await {
            Ok(frank_rpc::protocol::ServerMsg::Ok { .. }) => Ok(()),
            Ok(other) => Err(anyhow!(
                "subscribing to the daemon panel feed: expected an ok reply, got {other:?}"
            )),
            // A subscribe that no answer comes back for is not a cut: the chat opens without the panel
            // feed and says so. Every handshake runs this arm (first connect, reattach, a retried pass),
            // so a retried pass that times out again adds the warning again.
            Err(ClientError::Io(error)) if frank_rpc::host::is_call_timeout(&error) => {
                let warning = format!(
                    "{:#}",
                    anyhow::Error::new(ClientError::Io(error))
                        .context("subscribing to the daemon panel feed")
                );
                self.warnings
                    .borrow_mut()
                    .push(format!("{warning}; the chat opened without the panel feed"));
                Ok(())
            }
            Err(error) => {
                Err(anyhow::Error::new(error).context("subscribing to the daemon panel feed"))
            }
        }
    }
    /// The `max_bytes` an attach or open asks for: the attach window's budget under the daemon's
    /// capabilities, `None` until a hello has answered.
    /// Asks the daemon for the process list (`Subscribe.process_list`) while the Devices tab is drawn, and for the
    /// reply text of the `viewed` lanes only (`Subscribe.viewed`), with the last `reply_chars` characters of every
    /// other lane's (`Subscribe.reply_chars`). A second `Subscribe` on a connection replaces its feed
    /// subscription (frank-daemon `server.rs`), so the subscription is sent again when any of them changed. A refused answer is a warning. While the connection is cut there is nothing to send: the next handshake subscribes with what is kept here.
    pub fn set_feed_wants(&self, process_list: bool, viewed: BTreeSet<String>, reply_chars: usize) {
        let held = (
            self.process_list.replace(process_list),
            self.reply_chars.replace(reply_chars),
        );
        let same = held == (process_list, reply_chars) && *self.viewed.borrow() == viewed;
        if same {
            return;
        }
        *self.viewed.borrow_mut() = viewed;
        if self.is_cut() {
            return;
        }
        let patches = self
            .capabilities
            .borrow()
            .as_ref()
            .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::PANEL_PATCH));
        let Ok(caller) = self.caller() else {
            return;
        };
        let request = self.feed_request(patches);
        let warnings = self.warning_sink.borrow().clone();
        tokio::spawn(async move {
            let warning = match caller.call(Op::Subscribe(request)).await {
                Ok(frank_rpc::protocol::ServerMsg::Ok { .. }) => return,
                Ok(other) => format!(
                    "changing the daemon panel feed: expected an ok reply, got {other:?}"
                ),
                Err(error) => format!(
                    "{:#}",
                    anyhow::Error::new(error).context("changing the daemon panel feed")
                ),
            };
            if let Some(sink) = warnings {
                let _ = sink.send(warning);
            }
        });
    }
    pub(super) fn attach_window(&self) -> Option<usize> {
        let capabilities = self.capabilities.borrow();
        window_budget(capabilities.as_ref()?, self.local.attach_max_bytes)
    }
    /// Whether the daemon applies a model, a level or fast mode while a turn runs (`turn_settings`). `false`
    /// until a hello has answered, so a chat that has not connected keeps the settings for the reply's end.
    pub fn turn_settings(&self) -> bool {
        self.capabilities
            .borrow()
            .as_ref()
            .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::TURN_SETTINGS))
    }
    /// Whether the daemon serves clone, share, subagents, vibe, plan and profile while a turn runs (`busy_commands`).
    /// `false` until a hello has answered, so those commands wait for the reply's end.
    pub fn busy_commands(&self) -> bool {
        self.capabilities
            .borrow()
            .as_ref()
            .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::BUSY_COMMANDS))
    }
    /// Whether `/rewind` keeps the turns and can be undone (`rewind_undo`). An outside chat runs this build itself;
    /// otherwise `false` until a hello has answered.
    pub fn rewind_undo(&self) -> bool {
        matches!(self.turns, Turns::Outside(_))
            || self
                .capabilities
                .borrow()
                .as_ref()
                .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::REWIND_UNDO))
    }
    /// Whether the daemon takes `freeze`. `false` until a hello has answered.
    pub(super) fn serves_freeze(&self) -> bool {
        self.capabilities
            .borrow()
            .as_ref()
            .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::FREEZE))
    }
    /// Whether the daemon takes `Op::Approvals`. `false` until a hello has answered.
    pub(super) fn serves_approvals(&self) -> bool {
        self.capabilities
            .borrow()
            .as_ref()
            .is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::APPROVALS))
    }
    /// One `mirror` that asks for the attach window. The first mirror after every attach uses it, and so does the re-seed after a compaction.
    pub async fn refresh_with_window(&self) -> Result<()> {
        self.next_mirror_budget.set(self.attach_window());
        self.refresh().await
    }
    /// True when the connection closed or an earlier rejoin gave up, so the next use must rejoin.
    /// Outside chats are never cut: their turns wait on no daemon.
    pub(super) fn cut(&self) -> bool {
        if matches!(self.turns, Turns::Outside(_)) { return false; }
        self.link.get() == Link::Down || self.host().map(|h| h.is_closed()).unwrap_or(true)
    }
    /// How this chat starts its daemon again, `None` where it has no daemon of its own.
    pub fn relaunch(&self) -> Option<&Relaunch> {
        self.relaunch.as_ref()
    }
    /// True when the connection is closed or an earlier rejoin gave up.
    pub fn is_cut(&self) -> bool {
        self.cut()
    }
    /// Where the connection to the daemon stands, for the footer.
    pub fn link(&self) -> Link {
        self.link.get()
    }
    /// The peer machine this chat runs on, `None` on the local daemon.
    pub fn peer_name(&self) -> Option<String> {
        self.peer.borrow().as_ref().map(|peer| peer.name.clone())
    }
    /// Identifies the daemon this chat is attached to, for state bound to one daemon such as peer
    /// approval verdicts: `None` on the local daemon; on a peer, its machine name and address and
    /// the daemon it answered as (pid, start stamp and build).
    pub fn approval_owner(&self) -> Option<String> {
        let peer = self.peer.borrow();
        let peer = peer.as_ref()?;
        let id = self.daemon.borrow();
        Some(match id.as_ref() {
            Some(id) => format!(
                "{}@{}#{}:{}:{}",
                peer.name, peer.addr, id.pid, id.started_unix_ms, id.build
            ),
            None => format!("{}@{}", peer.name, peer.addr),
        })
    }
    /// A caller for a task beside the loop to ask the attached daemon's approval tickets, refusing a
    /// daemon older than this client that names no approvals capability. The caller stays on the
    /// connection it came from, so it cannot reach a daemon the chat attaches to later.
    pub fn approvals_caller(&self) -> Result<frank_rpc::host::Caller> {
        if !self.serves_approvals() {
            bail!("the daemon is older than this client and names no approvals capability; restart it (frank daemon restart)");
        }
        self.caller()
    }
    /// The running build's sha.
    pub fn build(&self) -> Option<&'static str> {
        self.build
    }
    /// Connects to the socket. When nothing answers and `daemon.autoStart` is on, the daemon is
    /// started first, without replacing a daemon that is already there: whoever replaced the old
    /// one owns that daemon's build.
    pub(super) async fn dial(&self) -> Result<()> {
        let peer_addr = self.peer.borrow().as_ref().map(|peer| peer.addr.clone());
        if let Some(addr) = peer_addr {
            // A peer machine's daemon is never started by this chat, so the dial waits only as
            // long as a local rejoin dials for its daemon.
            let dialed =
                tokio::time::timeout(self.local.reattach_wait, self.host()?.rejoin_tcp(&addr)).await;
            return match dialed {
                Ok(joined) => joined.map_err(daemon_down),
                Err(_) => Err(anyhow!(
                    "the peer daemon at {addr} did not answer within {:?}",
                    self.local.reattach_wait
                )),
            };
        }
        let rejoined = self.host()?.rejoin(&self.socket).await;
        match (rejoined, &self.relaunch) {
            (Err(_), Some(relaunch)) if relaunch.auto_start => {
                relaunch
                    .runtime
                    .start_daemon(&relaunch.paths, &relaunch.limits, relaunch.timeout)
                    .await?;
                self.host()?.rejoin(&self.socket).await.map_err(daemon_down)
            }
            (dialed, _) => dialed.map_err(daemon_down),
        }
    }
    /// One `RpcCommand` line of wire type `name`, with the daemon's `data` when the command succeeded.
    pub(super) async fn rpc_line(&self, name: &str, line: String) -> Result<Value> {
        self.ensure_host().await?; // outside: dial on first daemon-backed call, rejoin a closed host
        if matches!(self.turns, Turns::Outside(_)) { return Err(anyhow::anyhow!(super::OUTSIDE_PLACEMENT)); }
        call_rpc(&ChatInner::rpc_caller(self)?, name, line).await
    }
    /// One `RpcCommand`, with the daemon's `data` when the command succeeded.
    pub(super) async fn rpc(&self, command: RpcCommand) -> Result<Value> {
        let value = serde_json::to_value(&command)?;
        let name = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("RpcCommand has no type tag"))?;
        self.rpc_line(name, value.to_string()).await
    }
    /// Runs a command that changes the session, then refreshes the mirror. One place refreshes, so
    /// no mutation can leave a stale mirror behind it.
    pub(super) async fn mutate(&self, command: RpcCommand) -> Result<Value> {
        let data = self.rpc(command).await?;
        self.refresh().await?;
        Ok(data)
    }
    /// Detaches and drops the connection. The session and its lanes keep running in the daemon.
    pub async fn close(&self) {
        // The daemon unsubscribes a connection when it closes, which is the detach; there is no
        // session state to write on the way out.
    }
}

/// The start of the busy refusal a daemon sends when it cannot serve a request now; the daemon adds
/// `: <kind> needs an idle session`.
pub(super) const SESSION_BUSY: &str = "session is busy";

/// The start of the refusal a draining daemon answers a new turn with; it finishes `and refuses new turns`.
pub const DAEMON_DRAINING: &str = "the daemon is draining";

/// The calm line a chat shows while a restart holds its session.
const RESTART_NOTE: &str = "frank is restarting onto the new build; resuming your session";

/// The calm line a chat shows while a `!` run holds the session's chat and its open waits.
const BUSY_NOTE: &str = "a command holds this session's chat; the chat opens when it ends";

/// The line the starting frame shows while a call of the start times out and the chat retries it.
pub const SLOW_NOTE: &str = "daemon busy, retrying";

/// The pause between two mirror tries while the daemon refuses them. It is fixed at one second.
const RESTART_RETRY_PAUSE: Duration = Duration::from_secs(1);

/// The attach's first mirror. While the daemon refuses it as busy, the chat shows `RESTART_NOTE`
/// once and retries until `daemon.attachRetrySecs` has passed; any other error is returned as is.
async fn refresh_on_attach(chat: &ChatInner) -> Result<()> {
    let deadline = tokio::time::Instant::now() + chat.local.attach_retry;
    let mut warned = false;
    loop {
        match chat.refresh_with_window().await {
            Err(error)
                if error.to_string().starts_with(SESSION_BUSY)
                    && tokio::time::Instant::now() < deadline =>
            {
                if !warned {
                    chat.warnings.borrow_mut().push(RESTART_NOTE.to_owned());
                    warned = true;
                }
                tokio::time::sleep(RESTART_RETRY_PAUSE).await;
            }
            other => return other,
        }
    }
}

/// Which open a pass of `connect_as` makes: the first on the connection the chat has, a fresh one
/// after a bad record, or a retry after a cut. A reopen is the open again on the same connection after
/// a busy refusal; `first` says the refused open came from the First pass.
enum Pass {
    First,
    Fresh,
    Retry,
    Reopen { first: bool },
}

/// The warning that says why a fresh session replaced the old one.
fn fresh_warning(old_model: Option<&str>) -> String {
    let cap = frank_rpc::transport::record_cap();
    match old_model {
        Some(model) => format!(
            "the session is over rpc.recordMaxBytes ({cap} bytes), so frank started a fresh session on the same model {model}; the old session file is untouched"
        ),
        None => format!(
            "the session is over rpc.recordMaxBytes ({cap} bytes), so frank started a fresh session; the old session file is untouched"
        ),
    }
}

/// The error when no daemon answers the open within `wait`; `last` is the cut the last pass saw.
fn open_timeout(wait: Duration, last: Option<&anyhow::Error>) -> anyhow::Error {
    let reason = last.map_or_else(String::new, |error| format!(": {error:#}"));
    anyhow!(
        "the daemon closed the connection while the chat opened its session and none answered within {wait:?}{reason}"
    )
}

/// The open that starts a fresh session in place of one the daemon cannot read: the launch request
/// with a new target and no name, on `old_model` when the old session ran one, else the launch model.
fn fresh_request(launch: &OpenRequest, old_model: Option<String>) -> OpenRequest {
    OpenRequest {
        target: frank_rpc::protocol::Target::New,
        name: None,
        model: old_model.or_else(|| launch.model.clone()),
        ..launch.clone()
    }
}

/// Whether `error` is the connection closing under a request, as opposed to the daemon refusing
/// the request or a record the client cannot read. A record over the cap is an `InvalidData` error.
/// The reader ends the connection after any receive error, so the link is closed by then, but that
/// error is still an answer: a rejoin does not retry it.
pub(super) fn connection_cut(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<ClientError>() {
        Some(error) => client_cut(error),
        None => error
            .downcast_ref::<Down>()
            .is_some_and(|down| client_cut(&down.0)),
    }
}

/// Whether `error` is a chat call that gave up at the installed deadline, which `client_cut` does not
/// count as a cut. A slow daemon's start retries it.
fn call_timeout(error: &anyhow::Error) -> bool {
    let timed_out = |error: &ClientError| {
        matches!(error, ClientError::Io(error) if frank_rpc::host::is_call_timeout(error))
    };
    match error.downcast_ref::<ClientError>() {
        Some(error) => timed_out(error),
        None => error
            .downcast_ref::<Down>()
            .is_some_and(|down| timed_out(&down.0)),
    }
}

/// The daemon refused the request it was sent: its answer is an error reply, which the open returns as
/// `ClientError::Daemon`. Any other client error of a call is not a refusal.
fn refused_open(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ClientError>(),
        Some(ClientError::Daemon { .. })
    )
}

fn is_bad_record_error(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<ClientError>(), Some(ClientError::Io(error)) if frank_rpc::is_bad_record(error))
}

/// A bad record is a record the client cannot read at all (over the record cap, or not UTF-8).
fn client_cut(error: &ClientError) -> bool {
    match error {
        ClientError::NotRunning => true,
        // A deadline is an answer the chat can show. Treating it as a cut would rejoin and hide it.
        ClientError::Io(error) if frank_rpc::host::is_call_timeout(error) => false,
        ClientError::Io(error) => !frank_rpc::is_bad_record(error),
        _ => false,
    }
}

/// A daemon error that reads as the text a chat shows, and keeps the client error so a rejoin can
/// tell a lost connection from an answer.
#[derive(Debug)]
pub(super) struct Down(ClientError);

impl std::fmt::Display for Down {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            ClientError::NotRunning => {
                f.write_str("the daemon is not running: start it with `frank daemon start`")
            }
            other => write!(f, "{other}"),
        }
    }
}

impl std::error::Error for Down {}

/// The chat's open was never applied by the daemon: the daemon refused it, or the chat never reached
/// the daemon. A fork copy made for the open is the chat's to remove then. Any failure after an open
/// may have reached the daemon is not this, since the daemon may hold that session.
#[derive(Debug)]
struct NotOpened(anyhow::Error);

impl std::fmt::Display for NotOpened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for NotOpened {}

/// Whether `error` says the chat's open was never applied, see [`NotOpened`].
pub fn not_opened(error: &anyhow::Error) -> bool {
    error.is::<NotOpened>()
}

/// The error a chat reports when nothing answers on the socket.
pub(super) fn daemon_down(error: ClientError) -> anyhow::Error {
    anyhow::Error::new(Down(error))
}

