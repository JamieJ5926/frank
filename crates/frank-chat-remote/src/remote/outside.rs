//! A chat that runs its turns in its own process (`chat.placement = outside`): no daemon
//! connection for turns, so a killed, stopped or reloading daemon cannot stop a turn.

use super::{ChatInner, Turns};
use crate::env::{OutsideHandle, OutsideSession};
use anyhow::{Result, bail};
use frank_rpc::host::Host;
use std::path::PathBuf;
use std::cell::Ref;
use std::rc::Rc;

/// What an outside command answers while a new or switched session holds the in-process one.
pub(super) const SESSION_REPLACING: &str = "the session is being replaced: try again when it is open";

/// The in-process session, shared. Refused while it is being replaced.
pub(super) fn held(session: &OutsideHandle) -> Result<Ref<'_, dyn OutsideSession>> {
    session.try_borrow().map_err(|_| anyhow::anyhow!(SESSION_REPLACING))
}

/// [`held`] for a command the daemon refuses on a busy session.
pub(super) fn idle(session: &OutsideHandle) -> Result<Ref<'_, dyn OutsideSession>> {
    let held = held(session)?;
    if held.turn_running() {
        bail!("a turn is running: this command needs an idle session");
    }
    Ok(held)
}

impl ChatInner {
    /// The daemon connection. Absent for an outside chat until the first daemon-backed call.
    pub fn host(&self) -> Result<&Host> {
        self.host.get().ok_or_else(|| anyhow::anyhow!(super::DAEMON_AWAY))
    }
    /// Whether this chat runs its turns in its own process (outside placement). The app reads it
    /// to skip the daemon feed task and the pre-loop dial at startup.
    pub fn is_outside(&self) -> bool { matches!(self.turns, Turns::Outside(_)) }
    /// The refusal for a session command when this chat's turns run outside the daemon, `None` on the daemon.
    pub fn outside_refusal(&self) -> Option<&'static str> {
        matches!(self.turns, Turns::Outside(_)).then_some(super::OUTSIDE_PLACEMENT)
    }
    /// The daemon's caller, for a task that sends on the connection beside the loop.
    pub(super) fn caller(&self) -> Result<frank_rpc::host::Caller> {
        Ok(self.host()?.caller())
    }
    /// The caller a session `RpcCommand` goes out on. An outside chat's connection is unbound and the daemon
    /// refuses an `Rpc` on it, so the command answers that it does not work outside the daemon.
    pub(super) fn rpc_caller(chat: &ChatInner) -> Result<frank_rpc::host::Caller> {
        if matches!(chat.turns, Turns::Outside(_)) {
            return Err(anyhow::anyhow!(super::OUTSIDE_PLACEMENT));
        }
        chat.caller()
    }
    /// Takes a fresh connection on the socket when none is live, and says the daemon is back
    /// for an outside chat. A closed host rejoins in place (the same `Host` its queued callers
    /// and feed share); a missing one dials. A daemon chat's host is rejoined by its rejoin,
    /// which owns replacement, so an occupied closed cell is left to it. The panel subscription
    /// rides the connection however created; a failed subscribe warns and leaves the connection usable.
    pub async fn ensure_host(&self) -> Result<()> {
        let live = self.host.get().is_some_and(|host| !host.is_closed());
        if live {
            return Ok(());
        }
        if let Some(host) = self.host.get() {
            if matches!(self.turns, Turns::Daemon) {
                return Ok(());
            }
            host.rejoin(&self.socket).await.map_err(super::connection::daemon_down)?;
        } else {
            let host = Host::connect(&self.socket, self.local.subscriber_queue_depth).await.map_err(super::connection::daemon_down)?;
            let _ = self.host.set(host);
        }
        if matches!(self.turns, Turns::Outside(_)) {
            let patches = self.capabilities.borrow().as_ref().is_some_and(|capabilities| capabilities.has(frank_rpc::protocol::PANEL_PATCH));
            // The hello names the daemon's minor, which the feed subscription is written for.
            let _ = self.hello(false).await;
            let _ = self.subscribe_feed(patches).await;
        }
        self.send_warning("the daemon is back: lanes, the hub and the panel are reachable again".to_owned());
        Ok(())
    }
    /// Connects a chat whose turns run in this process, on `session`. No daemon connection.
    pub async fn connect_outside(session: OutsideHandle, socket: PathBuf, local: super::Local, trust_override: Option<bool>) -> Result<super::RemoteChat> {
        let mut chat = ChatInner::unattached(None, socket, local, trust_override);
        chat.turns = Turns::Outside(session);
        chat.refresh().await?;
        Ok(Rc::new(chat))
    }
}
