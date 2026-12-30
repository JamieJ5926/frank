//! The wake for an idle session. A child or background job completion starts a wake turn.
//!
//! The wait holds a `WakeWatch`, never the chat, so a command can still take the chat while the
//! wait parks. It re-checks its gate on every change the entry reports. It waits for the session to
//! be loaded and idle, not for a client to attach: a session whose clients have all detached wakes,
//! so work left running writes its result to the session file with nobody watching.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use frank_lanes::children::{LaneProgress, LaneSpawner};
use frank_runtime::lane_socket_spawner::SocketLanes;
use frank_runtime::runtime::WakeWatch;
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::run::Input;
use super::{Registry, SessionEntry};

/// The quiet time that ends a burst of child results; each new result starts it again.
const BURST_QUIET_SECS: u64 = 2;
const BURST_QUIET: Duration = Duration::from_secs(BURST_QUIET_SECS);
/// The longest a burst holds its first result.
const BURST_MAX_SECS: u64 = 10;
const BURST_MAX: Duration = Duration::from_secs(BURST_MAX_SECS);

impl Registry {
    /// Restarts the session's completion watch and child progress forwarder.
    ///
    /// While a command holds the chat, such as a `!` run a bind arrives during, the live watch
    /// stays: cancelling it here would start nothing, and a job settling later would wake nobody.
    pub fn watch_wakes(self: &Rc<Self>, entry: &Rc<SessionEntry>) {
        let Some(chat) = entry.chat() else {
            return;
        };
        let cancel = entry.start_wake();
        let mut events = chat.child_events();
        let target = Rc::downgrade(entry);
        let stop = cancel.clone();
        crate::slow_step::spawn_named("wake_child_events", async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    event = events.recv() => match event {
                        Ok(event) => match target.upgrade() {
                            Some(entry) => entry.broadcast(frank_rpc::protocol::ServerMsg::Event { event }),
                            None => break,
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });
        let Some(wakes) = chat.wake_watch() else {
            return;
        };
        let registry = Rc::clone(self);
        let entry = Rc::clone(entry);
        crate::slow_step::spawn_named("wake_loop", async move {
            registry.wake_loop(&entry, wakes, cancel).await;
        });
    }

    async fn wake_loop(
        self: &Rc<Self>,
        entry: &Rc<SessionEntry>,
        mut wakes: WakeWatch,
        cancel: CancellationToken,
    ) {
        let poll = Duration::from_millis(
            self.lanes
                .settings()
                .get::<frank_settings::lanes::LanesSettings>()
                .child_reap_poll_ms
                .max(1),
        );
        let mut gate = entry.gate();
        let remote = self
            .lanes
            .settings()
            .get::<frank_settings::daemon::DaemonSettings>()
            .lanes_elsewhere();
        let settings = self.lanes.settings().clone();
        let agent_dir = self.lanes.agent_dir().to_path_buf();
        let mut probe: Option<oneshot::Receiver<HashMap<String, LaneProgress>>> = None;
        loop {
            if !self.ready(entry, &mut gate, &cancel).await {
                return;
            }
            // The hold claims nothing, so a daemon that stops in it leaves every result undelivered in
            // the children ledger. The session is checked again after it: a user line may have come.
            if wakes.burst_open()
                && !(self.hold_burst(entry, &mut wakes, &mut gate, &cancel).await
                    && self.ready(entry, &mut gate, &cancel).await)
            {
                return;
            }
            let messages = wakes.take();
            if !messages.is_empty() {
                self.start(entry, Input::Wake(messages));
                continue;
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                settled = wakes.settled() => {
                    if !settled {
                        return;
                    }
                }
                received = async {
                    match probe.as_mut() {
                        Some(rx) => rx.await.ok(),
                        None => None,
                    }
                }, if probe.is_some() => {
                    probe = None;
                    if let Some(map) = received
                        && !map.is_empty()
                        && !entry.running()
                        && !entry.queued()
                        && let Some(chat) = entry.chat()
                    {
                        if let Err(error) = chat.readopt_children_known(&map) {
                            eprintln!("frank-daemon: idle chat child ledger readopt failed: {error:#}");
                        }
                        drop(chat);
                    }
                }
                () = tokio::time::sleep(poll) => {
                    // Local lanes readopt in place; a split root (SocketLanes) only reads the
                    // ledger locally on the tick and asks the lane daemon from a blocking thread,
                    // then adopts when it answers, so an idle root never waits on the lane socket.
                    if !entry.running() && !entry.queued() {
                        if let Some(chat) = entry.chat() {
                            if !remote {
                                if let Err(error) = chat.readopt_children() {
                                    eprintln!("frank-daemon: idle chat child ledger readopt failed: {error:#}");
                                }
                                drop(chat);
                            } else if probe.is_none() {
                                let owed = chat.owed_child_lanes();
                                drop(chat);
                                match owed {
                                    Ok(lanes) if !lanes.is_empty() => {
                                        let settings = settings.clone();
                                        let agent_dir = agent_dir.clone();
                                        let (tx, rx) = oneshot::channel();
                                        tokio::task::spawn_blocking(move || {
                                            let mut map = HashMap::new();
                                            if let Ok(spawner) =
                                                SocketLanes::from_settings(&settings, &agent_dir)
                                            {
                                                let wanted: Vec<&str> =
                                                    lanes.iter().map(String::as_str).collect();
                                                for (lane, progress) in
                                                    lanes.iter().zip(spawner.progress_all(&wanted))
                                                {
                                                    if let Some(progress) = progress {
                                                        map.insert(lane.clone(), progress);
                                                    }
                                                }
                                            }
                                            let _ = tx.send(map);
                                        });
                                        probe = Some(rx);
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        eprintln!("frank-daemon: idle chat child ledger read failed: {error:#}");
                                    }
                                }
                            } else {
                                drop(chat);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Wait for the rest of a burst of child results, so one turn reads them all: until the quiet
    /// time or the cap passes, the burst closes, or the session stops being idle. False when
    /// cancelled or closed.
    async fn hold_burst(
        &self,
        entry: &SessionEntry,
        wakes: &mut WakeWatch,
        gate: &mut watch::Receiver<u64>,
        cancel: &CancellationToken,
    ) -> bool {
        let now = Instant::now();
        let (end, mut quiet) = (now + BURST_MAX, now + BURST_QUIET);
        while wakes.burst_open() && !entry.running() && !entry.queued() && !self.is_stopping() {
            tokio::select! {
                () = cancel.cancelled() => return false,
                () = tokio::time::sleep_until(quiet.min(end)) => break,
                settled = wakes.next_in_burst() => {
                    if !settled {
                        return false;
                    }
                    quiet = Instant::now() + BURST_QUIET;
                }
                changed = gate.changed() => {
                    if changed.is_err() {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Wait until the session is loaded and idle. False when cancelled or closed.
    ///
    /// A session with no client attached still wakes: a child or job that settles starts the turn
    /// and writes it to the session file, so work started from a client that has since detached
    /// keeps moving. The turn's `ServerMsg::Wake` reaches nobody when no client is attached, and
    /// an ask it raises aborts for the same reason, so a detached wake runs unattended.
    async fn ready(
        &self,
        entry: &SessionEntry,
        gate: &mut watch::Receiver<u64>,
        cancel: &CancellationToken,
    ) -> bool {
        loop {
            if entry.chat().is_some() && !entry.running() && !entry.queued() && !self.is_stopping()
            {
                return true;
            }
            tokio::select! {
                () = cancel.cancelled() => return false,
                changed = gate.changed() => {
                    if changed.is_err() {
                        return false;
                    }
                }
            }
        }
    }
}
