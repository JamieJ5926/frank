//! Agent registry, id resolution and receipts for the messaging hub.
//!
//! Lifted from the donor `crates/frank_orch/src/broker.rs` and `hub_backend.rs`
//! (`resolve_peer`, `broadcast`) at commit b134a9536. earlier Frank has no session
//! tree, so the rows are flat and carry their own parent link.

use std::collections::BTreeMap;

/// Whether `peer` names the root agent: the alias `root`, or the configured root name.
pub fn names_root(peer: &str, root: &str) -> bool {
    peer == "root" || peer == root
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentState {
    Running,
    Idle,
    /// Its turn is over and nothing wakes it: it takes no mail, but still sends its own report.
    Finishing,
    Parked,
}

impl AgentState {
    /// Whether mail sent to an agent in this state can still be read.
    pub fn takes_mail(self) -> bool {
        !matches!(self, Self::Finishing | Self::Parked)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    pub id: String,
    pub parent: Option<String>,
    pub name: String,
    /// The daemon lane this agent runs as, when it is one.
    pub lane: Option<String>,
    pub seat: String,
    pub model: String,
    pub state: AgentState,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Receipt {
    /// The hub ring's id for this send. The relay journal writes the same id. Not part of the
    /// tool result.
    #[serde(skip)]
    pub id: String,
    pub to: String,
    pub delivered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Broker {
    rows: BTreeMap<String, AgentRow>,
}

impl Broker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds or replaces the row for `id`, starting it `Running` with no seat or model and keeping
    /// any lane it already ran as. A name
    /// another row already holds falls back to the id: two rows sharing a name would make `resolve`
    /// refuse that name for both, and a label nobody can address is worse than the id.
    pub fn register(&mut self, id: &str, parent: Option<&str>, name: &str) -> AgentRow {
        let taken = self
            .rows
            .values()
            .any(|row| row.id != id && row.name == name);
        let row = AgentRow {
            id: id.to_owned(),
            parent: parent.map(str::to_owned),
            name: if taken {
                id.to_owned()
            } else {
                name.to_owned()
            },
            // A revive registers its child again, possibly after the lane bound itself.
            lane: self.rows.get(id).and_then(|row| row.lane.clone()),
            seat: String::new(),
            model: String::new(),
            state: AgentState::Running,
        };
        self.rows.insert(id.to_owned(), row.clone());
        row
    }

    /// Sets the seat and model of a registered agent. Unknown ids are ignored.
    pub fn bind(&mut self, id: &str, seat: &str, model: &str) {
        if let Some(row) = self.rows.get_mut(id) {
            row.seat = seat.to_owned();
            row.model = model.to_owned();
        }
    }

    /// Records the daemon lane a registered agent runs as. Unknown ids are ignored.
    pub fn bind_lane(&mut self, id: &str, lane: &str) {
        if let Some(row) = self.rows.get_mut(id) {
            row.lane = Some(lane.to_owned());
        }
    }

    /// The id of the agent that runs as `lane`.
    pub fn agent_of_lane(&self, lane: &str) -> Option<String> {
        self.rows
            .values()
            .find(|row| row.lane.as_deref() == Some(lane))
            .map(|row| row.id.clone())
    }

    /// Sets the lifecycle state of a registered agent. Unknown ids are ignored.
    pub fn set_state(&mut self, id: &str, state: AgentState) {
        if let Some(row) = self.rows.get_mut(id) {
            row.state = state;
        }
    }

    /// Removes the row for `id` only when it is `Parked`: a live agent keeps its row. Returns whether
    /// a row was removed.
    pub fn forget(&mut self, id: &str) -> bool {
        if self
            .rows
            .get(id)
            .is_some_and(|row| row.state == AgentState::Parked)
        {
            self.rows.remove(id);
            return true;
        }
        false
    }

    pub fn get(&self, id: &str) -> Option<&AgentRow> {
        self.rows.get(id)
    }

    /// Every row in id order.
    pub fn rows(&self) -> Vec<AgentRow> {
        self.rows.values().cloned().collect()
    }

    /// Maps a peer to a registered agent id.
    ///
    /// `root` is the root agent's id. The alias `root` and the configured root
    /// name both map to it while its row exists. Otherwise an exact id wins, then
    /// a display name that matches exactly one row.
    pub fn resolve(&self, peer: &str, root: &str) -> Result<String, String> {
        if names_root(peer, root) && self.rows.contains_key(root) {
            return Ok(root.to_owned());
        }
        if self.rows.contains_key(peer) {
            return Ok(peer.to_owned());
        }
        let mut named = self.rows.values().filter(|row| row.name == peer);
        match (named.next(), named.next()) {
            (Some(row), None) => Ok(row.id.clone()),
            _ => Err(format!("unknown agent: {peer}")),
        }
    }

    /// Every agent id except `from`, in id order.
    pub fn targets(&self, from: &str) -> Vec<String> {
        self.rows
            .keys()
            .filter(|id| id.as_str() != from)
            .cloned()
            .collect()
    }
}
