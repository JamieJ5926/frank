//! The chat's feed from the daemon. The daemon samples the host and pushes the panel document on
//! its own tick. This task keeps the daemon running and forwards each push, so the chat holds no
//! sampler of its own.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use frank_settings::daemon::DaemonSettings;
use frank_rpc::client::UnixClient;
use frank_rpc::daemon::{DaemonPaths, Limits};
use frank_rpc::protocol::ServerMsg;
use frank_panel_wire::PanelState;
use tokio::sync::Notify;

use frank_daemon_control::daemon_spawn;

use super::super::remote::{Idle, RemoteChat as Chat};
use super::Ui;
use super::wake::Next;
use crate::tab_mode::lane_view::{self, FeedLanes};
use anyhow::Result;
use ratatui::crossterm::event::Event;
use tokio::sync::mpsc;

/// How long the feed waits before it tries the daemon again: after a failed start, or after the
/// socket closes. The tab mode's feed and its lane views wait the same.
pub(crate) const RETRY: Duration = Duration::from_millis(250);

/// What the feed task hands the chat.
pub(super) enum Feed {
    /// A panel document the daemon pushed.
    State(Box<PanelState>),
    /// Why the daemon could not be reached. Sent once per outage, not once per retry.
    Unavailable(String),
}

/// Daemon-return hub catch-up for an outside chat: the first feed document after an outage
/// (`Unavailable` once per outage, feed.rs `run`) polls its wake once, off the input path, gated
/// like the idle select (no open overlay, no switch in flight). The hub's pointed-up-to seq is the
/// dedupe, so mail held while the daemon was away is claimed once on its return and a second
/// reconnect finds nothing unpointed. A non-wake poll exits the pending wait cleanly, leaving any
/// notice for the hub tick, exactly as the `Woken::Hub` arm does.
pub(super) async fn catch_up(
    ui: &mut Ui<'_>,
    chat: &mut Chat,
    keys: &mut mpsc::UnboundedReceiver<Event>,
    overlay_open: bool,
    has_hub: bool,
) -> Result<Option<Next>> {
    if !chat.is_outside() || overlay_open || ui.switching.is_some() || !has_hub || !ui.feed.take_outage() {
        return Ok(None);
    }
    match tokio::time::timeout(Duration::ZERO, chat.next_completion()).await {
        Ok(Idle::Wake(messages)) if !messages.is_empty() => {
            Ok(Some(ui.woken_notices(chat, keys, messages).await?))
        }
        _ => Ok(None),
    }
}

/// The newest feed the task has not handed the chat yet. A push that lands before the chat takes the
/// last one replaces it: the chat draws only the newest document, so a queue of documents would hold
/// every stale copy until the chat caught up.
pub(super) struct Latest {
    slot: Mutex<Option<Feed>>,
    wake: Notify,
    outage: Mutex<bool>,
}

impl Latest {
    fn put(&self, feed: Feed) {
        if matches!(feed, Feed::Unavailable(_)) {
            *self.outage.lock().unwrap_or_else(PoisonError::into_inner) = true;
        }
        *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(feed);
        self.wake.notify_one();
    }

    /// Whether a feed outage happened since the last catch-up; taking it clears it, so only the
    /// first document after an outage (the daemon's return) triggers one hub poll.
    fn take_outage(&self) -> bool {
        std::mem::take(&mut *self.outage.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Waits for the next feed the task left in the slot.
    pub(super) async fn take(&self) -> Feed {
        loop {
            if let Some(feed) = self
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                return feed;
            }
            self.wake.notified().await;
        }
    }

    /// Waits for the next panel document the task left in the slot. A busy loop takes documents
    /// only; an outage stays for the idle loop, because a warning row pushed while a `!` command
    /// streams would split the command's output row (`bash::chunk` appends to the last row).
    pub(super) async fn take_state(&self) -> Box<PanelState> {
        loop {
            let state = self
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take_if(|feed| matches!(feed, Feed::State(_)));
            if let Some(Feed::State(state)) = state {
                return state;
            }
            self.wake.notified().await;
        }
    }
}

/// The empty slot the chat takes from. It stays empty until `subscribe` starts the task that fills it.
pub(super) fn slot() -> Arc<Latest> {
    Arc::new(Latest {
        slot: Mutex::new(None),
        wake: Notify::new(),
        outage: Mutex::new(false),
    })
}

/// Starts the feed task that fills `latest`. The task ends when the chat drops its slot. An outside
/// chat gets the same task with auto-start turned off for it: it reconnects when a daemon answers but
/// never starts one, so a killed or stopped daemon stays down and the chat's own turns are never
/// waiting on this task.
pub(super) fn subscribe(
    latest: Arc<Latest>,
    mut settings: DaemonSettings,
    limits: Limits,
    agent_dir: &Path,
    outside: bool,
) {
    if outside {
        settings.auto_start = false;
    }
    tokio::spawn(run(latest, settings, limits, agent_dir.to_path_buf()));
}

async fn run(latest: Arc<Latest>, settings: DaemonSettings, limits: Limits, agent_dir: PathBuf) {
    let timeout = Duration::from_millis(settings.start_timeout_ms);
    let mut reported = false;
    let mut viewed = lane_view::feed_lanes();
    loop {
        let lanes = viewed.borrow_and_update().clone();
        match connect(&settings, &agent_dir, &limits, timeout, lanes).await {
            Ok(mut client) => {
                reported = false;
                loop {
                    let message = tokio::select! {
                        message = client.next_msg() => message,
                        Ok(()) = viewed.changed() => {
                            let lanes = viewed.borrow_and_update().clone();
                            match lanes.subscribe(&mut client, false).await {
                                Ok(()) => continue,
                                Err(_) => break,
                            }
                        }
                    };
                    match message {
                        Ok(Some(ServerMsg::Feed { state })) => {
                            if Arc::strong_count(&latest) == 1 {
                                return;
                            }
                            latest.put(Feed::State(state));
                        }
                        Ok(Some(_)) => {}
                        Ok(None) | Err(_) => break,
                    }
                }
            }
            Err(reason) => {
                if !reported {
                    reported = true;
                    if Arc::strong_count(&latest) == 1 {
                        return;
                    }
                    latest.put(Feed::Unavailable(reason));
                }
            }
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// Starts the daemon if nothing answers it and `daemon.autoStart` is on, then subscribes to its panel feed. Each reconnect runs
/// this again, so a daemon that exited while idle or was stopped is started once more.
async fn connect(
    settings: &DaemonSettings,
    agent_dir: &Path,
    limits: &Limits,
    timeout: Duration,
    lanes: FeedLanes,
) -> Result<UnixClient, String> {
    let paths = DaemonPaths::resolve(&settings.dir, agent_dir)
        .map_err(|error| format!("daemon.dir: {error}"))?;
    if settings.auto_start
        && daemon_spawn::start_due(daemon_spawn::probe(&paths.socket()).await.as_ref())
    {
        daemon_spawn::start_for_client(&paths, limits, timeout)
            .await
            .map_err(|error| error.to_string())?;
    }
    let mut client = UnixClient::connect(&paths.socket())
        .await
        .map_err(|error| error.to_string())?;
    lanes
        .subscribe(&mut client, false)
        .await
        .map_err(|error| error.to_string())?;
    Ok(client)
}
