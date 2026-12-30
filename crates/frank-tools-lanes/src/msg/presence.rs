//! Who is online and what each agent is doing, for the hub roster and `/agents`.
//!
//! Written from the MSG1 contract. The donor `crates/frank_orch/src/presence.rs` at commit
//! b134a9536 models collab-session presence, which this roster does not reuse; only its
//! convention of sorted member output carries over.

use std::collections::BTreeMap;

use super::broker::{AgentRow, AgentState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activity {
    pub doing: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceRow {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    pub state: AgentState,
    pub seat: String,
    pub model: String,
    pub doing: String,
    pub unread: u64,
}

/// Joins broker rows with activity and unread counts. Output keeps the broker's order, which is
/// id order. An agent with no activity has an empty `doing`; with no unread mail, `unread` is 0.
pub fn rows(
    broker: &[AgentRow],
    activity: &BTreeMap<String, Activity>,
    unread: &BTreeMap<String, u64>,
) -> Vec<PresenceRow> {
    broker
        .iter()
        .map(|row| PresenceRow {
            id: row.id.clone(),
            name: row.name.clone(),
            parent: row.parent.clone(),
            state: row.state,
            seat: row.seat.clone(),
            model: row.model.clone(),
            doing: activity
                .get(&row.id)
                .map(|a| a.doing.clone())
                .unwrap_or_default(),
            unread: unread.get(&row.id).copied().unwrap_or(0),
        })
        .collect()
}

/// Plain-text roster: a header row, then one row per agent with id, state, doing and unread.
/// An empty `doing` prints as `-`. Columns are padded to their widest cell.
pub fn table(rows: &[PresenceRow]) -> String {
    let mut cells: Vec<[String; 4]> = vec![[
        "id".to_owned(),
        "state".to_owned(),
        "doing".to_owned(),
        "unread".to_owned(),
    ]];
    for row in rows {
        cells.push([
            row.id.clone(),
            state_label(row.state).to_owned(),
            if row.doing.is_empty() {
                "-".to_owned()
            } else {
                row.doing.clone()
            },
            row.unread.to_string(),
        ]);
    }

    let mut widths = [0usize; 4];
    for line in &cells {
        for (width, cell) in widths.iter_mut().zip(line) {
            *width = (*width).max(cell.chars().count());
        }
    }

    cells
        .iter()
        .map(|line| {
            line.iter()
                .zip(widths)
                .map(|(cell, width)| format!("{cell:<width$}"))
                .collect::<Vec<_>>()
                .join("  ")
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn state_label(state: AgentState) -> &'static str {
    match state {
        AgentState::Running => "running",
        AgentState::Idle => "idle",
        AgentState::Finishing => "finishing",
        AgentState::Parked => "parked",
    }
}
