//! The Agents tab's view state: which roles are collapsed and where the cursor sits. In v2 the daemon
//! feed is the subscription, so this module holds no connection of its own.

use std::collections::BTreeSet;

use frank_panel_wire::AgentInfo;

use super::roots::Group;
use super::tree_view::{Row, visible};

#[derive(Debug, Clone, Default)]
pub struct AgentsView {
    pub collapsed: BTreeSet<String>,
    pub cursor: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selected<'a> {
    Role(&'a str),
    Agent(&'a AgentInfo),
}

impl AgentsView {
    pub fn toggle(&mut self, role: &str) {
        if !self.collapsed.remove(role) {
            self.collapsed.insert(role.to_owned());
        }
    }

    pub fn is_collapsed(&self, role: &str) -> bool {
        self.collapsed.contains(role)
    }

    /// The node under the cursor: the cursor indexes the body rows (headings and agents, never the
    /// count row), clamped to the last one.
    pub fn selected<'a>(&self, groups: &[Group<'a>], cap: usize) -> Option<Selected<'a>> {
        let body: Vec<Selected<'a>> = visible(groups, self, cap)
            .into_iter()
            .filter_map(|row| match row {
                Row::Role { role, .. } => Some(Selected::Role(role)),
                Row::Agent(agent) => Some(Selected::Agent(agent)),
                Row::Hidden(_) => None,
            })
            .collect();
        body.get(self.cursor.min(body.len().saturating_sub(1)))
            .copied()
    }
}
