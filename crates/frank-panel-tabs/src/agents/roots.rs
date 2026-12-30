//! The tab's tree of agents: one group per role, roles in byte order, agents in document order.

use std::collections::BTreeMap;

use frank_panel_wire::{AgentInfo, PanelState, SubagentState};

pub struct Group<'a> {
    pub role: &'a str,
    pub agents: Vec<&'a AgentInfo>,
}

impl Group<'_> {
    pub fn running(&self) -> usize {
        self.agents
            .iter()
            .filter(|agent| agent.state == SubagentState::Running)
            .count()
    }
}

pub fn groups(document: &PanelState) -> Vec<Group<'_>> {
    let mut by_role: BTreeMap<&str, Vec<&AgentInfo>> = BTreeMap::new();
    for agent in document.agents.as_deref().unwrap_or_default() {
        by_role.entry(agent.role.as_str()).or_default().push(agent);
    }
    by_role
        .into_iter()
        .map(|(role, agents)| Group { role, agents })
        .collect()
}
