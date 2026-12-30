//! The tab's body rows: a heading per role, its agents up to the cap, and one count row for the rest.

use frank_panel_wire::AgentInfo;

use super::roots::Group;
use super::subscribe::AgentsView;

pub enum Row<'a> {
    Role {
        role: &'a str,
        running: usize,
        total: usize,
        collapsed: bool,
    },
    Agent(&'a AgentInfo),
    Hidden(usize),
}

pub fn visible<'a>(groups: &[Group<'a>], view: &AgentsView, cap: usize) -> Vec<Row<'a>> {
    let mut rows = Vec::new();
    let mut left = cap;
    let mut hidden = 0;
    for group in groups {
        let collapsed = view.is_collapsed(group.role);
        rows.push(Row::Role {
            role: group.role,
            running: group.running(),
            total: group.agents.len(),
            collapsed,
        });
        if collapsed {
            continue;
        }
        for &agent in &group.agents {
            if left == 0 {
                hidden += 1;
            } else {
                left -= 1;
                rows.push(Row::Agent(agent));
            }
        }
    }
    if hidden > 0 {
        rows.push(Row::Hidden(hidden));
    }
    rows
}
