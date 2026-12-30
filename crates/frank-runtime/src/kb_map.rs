//! The knowledge base map a placement sends to a peer. A machine that sets `kb.dir` ships the text of
//! its map; the peer keeps it in its own agent folder, which `KbLocation` reads when the peer's own
//! `kb.dir` is empty.

use std::io;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use frank_fs::durable_write::durable_write;
use frank_memory::kb::{AGENT_MAP_FILE, KbLocation, RECEIVED_MAP_DIR};
use frank_rpc::commands::entries::Op;
use frank_rpc::commands::put_kb_map::PutKbMap;
use frank_rpc::forward::local_socket;
use frank_rpc::lane_client::{Connector, call_within_if};
use frank_rpc::protocol::PUT_KB_MAP;
use frank_settings::Settings;
use frank_settings::kb::KbSettings;
use frank_settings::lanes::LanesSettings;
use frank_settings::remote::Machine;
use frank_settings::rpc::RpcSettings;

/// Ships this machine's knowledge base map to `machine` at placement, logging a failure rather than
/// stopping the placement. `settings` is the global layer. Nothing is sent when its `kb.dir` is empty,
/// so a map this machine received is never sent on, or when the map file does not exist.
pub async fn ship_map(agent_dir: &Path, daemon_dir: &Path, machine: &Machine, settings: &Settings) {
    if let Err(error) = send_map(agent_dir, daemon_dir, machine, settings).await {
        eprintln!(
            "frank-daemon: knowledge base map not shipped to {}: {error:#}",
            machine.name
        );
    }
}

/// Sends the map's text over the forward the daemon keeps to `machine`. A relative `kb.dir` resolves
/// against `agent_dir`, the folder of the global settings file: a placement has no project of its own.
/// A daemon that does not name [`PUT_KB_MAP`] receives nothing and returns an error.
async fn send_map(
    agent_dir: &Path,
    daemon_dir: &Path,
    machine: &Machine,
    settings: &Settings,
) -> Result<()> {
    if settings.get::<KbSettings>().dir.trim().is_empty() {
        return Ok(());
    }
    let map = KbLocation::from_settings(settings, agent_dir, agent_dir)?.map;
    let max_reply_bytes = settings.get::<RpcSettings>().reply_max_bytes;
    let timeout = Duration::from_secs(settings.get::<LanesSettings>().call_timeout_secs);
    let connector = Connector::Peer {
        name: machine.name.clone(),
        socket: local_socket(daemon_dir, &machine.name),
    };
    tokio::task::spawn_blocking(move || {
        let text = match std::fs::read_to_string(&map) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => anyhow::bail!("cannot read {}: {error}", map.display()),
        };
        let op = Op::PutKbMap(PutKbMap { text });
        call_within_if(&connector, op, timeout, max_reply_bytes, PUT_KB_MAP)
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .map(|_| ())
            .ok_or_else(|| anyhow::anyhow!("the peer daemon does not take the map ({PUT_KB_MAP})"))
    })
    .await
    .map_err(|error| anyhow::anyhow!("map ship aborted: {error}"))?
}

/// Writes a map a placing machine sent to this machine's own agent folder, creating its `kb-received`
/// folder. A map written to `kb` would replace the machine's own `MAP.md` when its `kb.dir` names that
/// folder.
pub fn write_received(agent_dir: &Path, text: &str) -> io::Result<()> {
    let path = agent_dir.join(RECEIVED_MAP_DIR).join(AGENT_MAP_FILE);
    durable_write(&path, text.as_bytes()).map_err(io::Error::other)
}
