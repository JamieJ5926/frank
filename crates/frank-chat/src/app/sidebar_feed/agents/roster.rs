use std::sync::Mutex;

use chrono::{DateTime, Utc};
use frank_chat_look::ChatLook;
use frank_panel_wire::LaneInfo;
use frank_settings::Settings;
use frank_settings::devices::MachineSettings;
use frank_settings::remote::LOCAL;
use frank_sidebar::OrchestratedAgentSnapshot;
use frank_types::AgentSection;

use super::{
    Held, action, activity_at, last_tool, lane_model, lane_name, lane_state, micros_usd, non_empty,
    reply_rows, step_mark, token_split,
};

/// A lane row's start and, once it has settled, how long it ran. Both are read from the lane alone, never
/// from the publish clock.
pub(super) fn lane_times(lane: &LaneInfo) -> (Option<DateTime<Utc>>, Option<u64>) {
    let start = lane
        .started_ms
        .and_then(|ms| DateTime::from_timestamp_millis(i64::try_from(ms).ok()?));
    let duration = lane
        .started_ms
        .zip(lane.settled_ms)
        .map(|(started, settled)| settled.saturating_sub(started));
    (start, duration)
}

/// Holds the `machine.name` that `local_start` reads.
pub(super) fn note_machine(held: &Mutex<Held>, settings: &Settings) {
    held.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .machine_name
        .clone_from(&settings.get::<MachineSettings>().name);
}

/// The lane's start when this machine's clock stamped it: its host is empty, or this machine by
/// `frank_settings::remote::is_this_machine`'s rule (`local`, or a non-empty `machine.name`).
pub(super) fn local_start(lane: &LaneInfo, machine_name: &str) -> Option<DateTime<Utc>> {
    // An unset `machine_name` is empty, which only repeats the empty host.
    if ["", LOCAL, machine_name].contains(&lane.host.as_str()) {
        lane_times(lane).0
    } else {
        None
    }
}

/// A daemon lane no chat row lists: a parentless `frank lane spawn` lane, or another session's
/// lane. Its state, tokens, price, failure and report come from the lane, since no `task` row
/// carries them.
pub(super) fn roster_row(lane: &LaneInfo, look: &ChatLook) -> OrchestratedAgentSnapshot {
    let (input_tokens, output_tokens, cached_tokens) = token_split(Some(lane));
    let (dispatched_at, duration_ms) = lane_times(lane);
    OrchestratedAgentSnapshot {
        lane: lane.id.clone(),
        parent: lane.parent.clone(),
        session_id: None,
        seat: non_empty(&lane.seat),
        model: lane_model(lane),
        step: step_mark(lane),
        state: lane_state(lane.state).to_owned(),
        input_tokens,
        output_tokens,
        cached_tokens,
        cost_usd: lane.cost_micros.map(micros_usd),
        dispatched_at,
        duration_ms,
        last_activity_at: lane.last_activity_ms.and_then(activity_at),
        action: action(Some(lane), None, lane.request.as_ref()),
        last_tool: last_tool(lane.last_tool.as_ref(), look),
        streaming: reply_rows(lane),
        display_name: Some(lane_name(&lane.id, lane.label.as_deref(), None)),
        section: AgentSection::default(),
        error: lane.error.as_deref().and_then(non_empty),
        revivable: lane.revivable,
        playbook: lane.playbook.clone(),
        machine: non_empty(&lane.host),
        project: lane.project.clone(),
        session_cwd: lane.session_cwd.clone(),
    }
}
