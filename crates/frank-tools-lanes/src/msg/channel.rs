//! Group channel membership for the messaging hub.
//!
//! Lifted from the donor `ChannelIndex` in `crates/frank_orch/src/channel.rs` at commit
//! b134a9536. The dual index is kept: room -> channel -> agents for member listing, and
//! agent -> room -> channels for the reverse lookup and removal. Ordered maps and sets keep
//! output sorted without a sort pass, and emptied entries are pruned from both sides.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use frank_fs::durable_write::durable_write;
use frank_fs::ordered_writer::OrderedWriter;
use serde::{Deserialize, Serialize};

type Nested = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

static WRITER: OnceLock<Option<OrderedWriter>> = OnceLock::new();

fn writer() -> Option<&'static OrderedWriter> {
    WRITER
        .get_or_init(|| OrderedWriter::start("frank-channel-writer").ok())
        .as_ref()
}

/// Waits until every membership write queued through the ordered writer has run. Flushes only a
/// writer already initialised, so a reader that never persisted spawns no thread.
pub(super) fn flush() {
    if let Some(Some(writer)) = WRITER.get() {
        writer.flush();
    }
}

#[derive(Debug, Default)]
pub struct ChannelIndex {
    by_room_channel: Nested,
    by_agent: Nested,
}

/// One persisted channel membership, as written to `channels.json` under the hub dir.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MembershipRow {
    agent: String,
    room: String,
    channel: String,
}

fn memberships_path(dir: &Path) -> PathBuf {
    dir.join("channels.json")
}

impl ChannelIndex {
    /// The persisted memberships under `dir`, or an empty index when the file is missing or
    /// garbled: a corrupt `channels.json` starts the hub with no channels instead of failing to
    /// open.
    pub fn load(dir: &Path) -> Self {
        flush();
        let mut index = Self::new();
        let Ok(bytes) = std::fs::read(memberships_path(dir)) else {
            return index;
        };
        let Ok(rows) = serde_json::from_slice::<Vec<MembershipRow>>(&bytes) else {
            return index;
        };
        index.restore(
            &rows
                .into_iter()
                .map(|row| (row.agent, row.room, row.channel))
                .collect::<Vec<_>>(),
        );
        index
    }

    /// Writes every membership in this index to `channels.json` under `dir`, durably (temp file,
    /// fsync, rename), so subscriptions survive a daemon reload and a `Hub` reopen in the same
    /// dir. This is the memberships' own file: it never touches an inbox's `{key}.jsonl`,
    /// `.cursor`, `.pointed` or `.seq.lock` files.
    pub fn persist(&self, dir: &Path) -> Result<()> {
        let bytes = self.encode()?;
        let path = memberships_path(dir);
        if let Some(writer) = writer() {
            let job_path = path.clone();
            let job_bytes = bytes.clone();
            if writer
                .submit(move || {
                    let _ = durable_write(&job_path, &job_bytes);
                })
                .is_ok()
            {
                return Ok(());
            }
        }
        durable_write(&path, &bytes)
    }

    /// Queues the write behind any earlier persist and waits for it to finish, returning its error.
    pub fn persist_and_wait(&self, dir: &Path) -> Result<()> {
        let bytes = self.encode()?;
        let path = memberships_path(dir);
        if let Some(writer) = writer() {
            let job_path = path.clone();
            let job_bytes = bytes.clone();
            if let Some(result) =
                writer.submit_and_wait(move || durable_write(&job_path, &job_bytes))
            {
                return result;
            }
        }
        durable_write(&path, &bytes)
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let rows: Vec<MembershipRow> = self
            .entries()
            .into_iter()
            .map(|(agent, room, channel)| MembershipRow {
                agent,
                room,
                channel,
            })
            .collect();
        serde_json::to_vec(&rows).context("encoding channel memberships")
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&mut self, agent: &str, room: &str, channel: &str) {
        self.by_room_channel
            .entry(room.to_owned())
            .or_default()
            .entry(channel.to_owned())
            .or_default()
            .insert(agent.to_owned());
        self.by_agent
            .entry(agent.to_owned())
            .or_default()
            .entry(room.to_owned())
            .or_default()
            .insert(channel.to_owned());
    }

    pub fn unsubscribe(&mut self, agent: &str, room: &str, channel: &str) {
        detach(&mut self.by_room_channel, room, channel, agent);
        detach(&mut self.by_agent, agent, room, channel);
    }

    pub fn remove_agent(&mut self, agent: &str) -> bool {
        let Some(rooms) = self.by_agent.remove(agent) else {
            return false;
        };
        for (room, channels) in rooms {
            for channel in channels {
                detach(&mut self.by_room_channel, &room, &channel, agent);
            }
        }
        true
    }

    /// Every membership as an owned `(agent, room, channel)` triple, in room, channel, agent
    /// order. This is the snapshot the hub persists so memberships survive a reopen.
    fn entries(&self) -> Vec<(String, String, String)> {
        let mut entries = Vec::new();
        for (room, channels) in &self.by_room_channel {
            for (channel, agents) in channels {
                for agent in agents {
                    entries.push((agent.clone(), room.clone(), channel.clone()));
                }
            }
        }
        entries
    }

    /// Replaces both indexes with `entries`, rebuilding each side through `subscribe` so the
    /// dual index and its pruning stay exactly as a live subscribe left them.
    fn restore(&mut self, entries: &[(String, String, String)]) {
        *self = Self::default();
        for (agent, room, channel) in entries {
            self.subscribe(agent, room, channel);
        }
    }

    pub fn members(&self, room: &str, channel: &str) -> Vec<String> {
        self.by_room_channel
            .get(room)
            .and_then(|channels| channels.get(channel))
            .map(|agents| agents.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn list_channels(&self, room: &str) -> Vec<(String, usize)> {
        self.by_room_channel
            .get(room)
            .map(|channels| {
                channels
                    .iter()
                    .map(|(name, agents)| (name.clone(), agents.len()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Removes `leaf` from `index[outer][inner]`, pruning each level it empties.
fn detach(index: &mut Nested, outer: &str, inner: &str, leaf: &str) {
    let Some(inners) = index.get_mut(outer) else {
        return;
    };
    if let Some(leaves) = inners.get_mut(inner) {
        leaves.remove(leaf);
        if leaves.is_empty() {
            inners.remove(inner);
        }
    }
    if inners.is_empty() {
        index.remove(outer);
    }
}
