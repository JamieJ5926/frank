use frank_panel_wire::{AgentInfo, AgentOrigin, SubagentInfo, SubagentState};

use frank_lanes::children::{ChildResult, ChildStatus};

pub fn subagent_views(children: &[ChildResult]) -> Vec<SubagentInfo> {
    children.iter().map(subagent_info).collect()
}

/// The `agents` rows one session contributes: its `task` children, kept after they settle.
pub fn agent_rows(parent: Option<&str>, children: &[ChildResult]) -> Vec<AgentInfo> {
    children
        .iter()
        .map(|child| {
            let info = subagent_info(child);
            AgentInfo {
                id: info.id,
                label: child.name.clone().filter(|name| !name.is_empty()),
                role: info.seat,
                state: info.state,
                model: info.model,
                parent: parent.map(str::to_owned),
                session: parent.map(str::to_owned),
                transcript: child.transcript.clone(),
                origin: AgentOrigin::Task,
                lane: child.lane.clone(),
                last_event: Some(agent_last_event(child)),
                last_tool: None,
                activity: None,
                duration_ms: info.duration_ms,
                loaded: None,
                host: String::new(),
                glyph: String::new(),
                request: None,
                class: None,
                owner: None,
                next_action: None,
            }
        })
        .collect()
}

/// The last thing the tree saw the child doing. A running child reports its turn and tool count, a
/// failed one its error, and a settled one its end state.
pub fn agent_last_event(child: &ChildResult) -> String {
    match child.status {
        ChildStatus::Failed => child
            .error
            .clone()
            .filter(|error| !error.is_empty())
            .unwrap_or_else(|| "failed".to_owned()),
        ChildStatus::Cancelled => "cancelled".to_owned(),
        ChildStatus::Budget => "budget".to_owned(),
        ChildStatus::Completed => "completed".to_owned(),
        ChildStatus::Running if child.turns == 0 && child.tool_count == 0 => "starting".to_owned(),
        ChildStatus::Running => format!("turn {}, {} tools", child.turns, child.tool_count),
    }
}

fn subagent_info(child: &ChildResult) -> SubagentInfo {
    SubagentInfo {
        id: Some(child.id.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| child.name.clone().filter(|name| !name.is_empty()))
            .unwrap_or_else(|| (child.index + 1).to_string()),
        seat: child.agent.clone(),
        model: (!child.model.is_empty()).then(|| child.model.clone()),
        state: subagent_state(child.status),
        // A running child's clock starts at 0 before the first tick, which is no time yet, not a
        // measured zero.
        duration_ms: Some(child.duration_ms)
            .filter(|ms| *ms > 0 || child.status != ChildStatus::Running),
    }
}

fn subagent_state(status: ChildStatus) -> SubagentState {
    match status {
        ChildStatus::Running => SubagentState::Running,
        ChildStatus::Completed => SubagentState::Completed,
        ChildStatus::Failed => SubagentState::Failed,
        // A spent budget is a child that stopped short of its assignment, so the panel shows it
        // as failed; the task envelope keeps the exact word.
        ChildStatus::Cancelled => SubagentState::Cancelled,
        ChildStatus::Budget => SubagentState::Failed,
    }
}
