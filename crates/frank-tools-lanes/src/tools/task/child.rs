//! One child's result, the details a call returns, and the words a child's status has.

use std::path::PathBuf;
use std::rc::Rc;

use frank_types::Usage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use frank_lanes::children::{ChildId, ChildResult, ChildRow, ChildStatus, LaneProgress, LaneSpawner};

use super::label::label_of;
use super::params::TaskItem;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDetails {
    pub results: Vec<ChildResult>,
    /// The ids a partial `task wait` result still waits on, so the card can name them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running: Vec<String>,
}

/// One running child's transcript path in a tick's transcript list. `index` is the child's position in the call's results; `id` names it to the chat's roster.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskTranscript {
    pub index: usize,
    pub id: ChildId,
    pub transcript: PathBuf,
}

/// A tick's transcript list: every running child's path, cumulative. It is its own update with no `results`, so no wake row carries a path.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskTranscripts {
    pub transcripts: Vec<TaskTranscript>,
}

pub(super) fn new_child_result(
    index: usize,
    id: ChildId,
    item: &TaskItem,
    agent: String,
) -> ChildResult {
    ChildResult {
        index,
        id,
        // The materialized derived name when the spawn set one, else the same derivation
        // `label_of` makes, so a result built before materialization still names its job.
        name: Some(label_of(item)),
        agent,
        task: item.objective().unwrap_or_default(),
        model: String::new(),
        status: ChildStatus::Running,
        output: String::new(),
        data: None,
        error: None,
        duration_ms: 0,
        turns: 0,
        tool_count: 0,
        usage: Usage::default(),
        transcript: None,
        lane: None,
        action: None,
        tokens: None,
        brief: None,
    }
}

/// A child a `task wait` is on, as its row reads now: its settled result once it has one, else a
/// running result that carries the seat, model and time it has run so far.
pub(super) fn waiting_result(index: usize, row: &ChildRow) -> ChildResult {
    if let Some(result) = row.phase.result() {
        return result.clone();
    }
    ChildResult {
        index,
        id: row.id.clone(),
        // The row's stored label (the allocate label), so a wait keeps the child's name
        // instead of erasing it and the roster merge replacing the row wholesale.
        // A row this process did not spawn has no label, and the chat's pinned card reads the
        // missing name as a spawn card nothing updates any more.
        name: (!row.label.is_empty()).then(|| row.label.clone()),
        agent: row.seat.clone(),
        task: String::new(),
        model: row.model.clone(),
        status: ChildStatus::Running,
        output: String::new(),
        data: None,
        error: None,
        duration_ms: row.started.elapsed().as_millis() as u64,
        turns: 0,
        tool_count: 0,
        usage: Usage::default(),
        transcript: None,
        // The roster replaces the child's record with this one, so it has to keep the lane.
        lane: row.lane.clone(),
        action: None,
        tokens: None,
        brief: None,
    }
}

/// Whether a `task` wait has held a stalled child for a full `stall_secs` since it opened. The daemon decides
/// which child is stalled (its own lane flag, so a child with a tool in flight is never one); this hold is the
/// wait's own rule. A wait that opens on a child already silent holds one threshold before it returns it, so a
/// parent that waits again gets one return per threshold, not one per turn. `stall_secs` 0 turns the return off,
/// as it turns the flag off.
pub(super) fn hold_passed(waited_since_ms: u64, now_ms: u64, stall_secs: u64) -> bool {
    stall_secs > 0 && now_ms.saturating_sub(waited_since_ms) > stall_secs.saturating_mul(1000)
}

/// The line a `task` wait names a still-running child with when it has held past `lanes.stallSecs`,
/// or `None` when the daemon shows nothing to report. The state comes from the one `LaneProgress`
/// read the wait already makes; no second read per helper.
///
/// Only a lane with no sign of life names `frank lane cancel`: a helper thinking on an open model
/// request, running a tool call or waiting for a build place is alive, and a parent that acts on
/// cancel advice for it kills work that was going on.
pub(super) fn wait_note(
    id: &str,
    lane: &str,
    progress: &LaneProgress,
    waited_for_ms: u64,
    now_ms: u64,
) -> Option<String> {
    if progress.state.is_settled() {
        return None;
    }
    let keep_waiting =
        "Keep waiting; call task wait again — a helper may think for minutes.";
    // The daemon's own stalled flag requires no tool call, no yield hold and no open model request,
    // so this is the one case where the helper's request has died. It comes before any activity word,
    // so a cached build queue on a mirror whose peer went dark cannot hide the loss of contact.
    if progress.stalled {
        return Some(format!(
            "{id} ({lane}) has no sign of life for {}. It is still running and was not cancelled. Call task wait again to keep waiting, or cancel it with `frank lane cancel {lane}`.",
            age_words(waited_for_ms)
        ));
    }
    if let Some(since) = progress.inflight_since {
        return Some(format!(
            "{id} ({lane}) is thinking for {}. {keep_waiting}",
            age_words(now_ms.saturating_sub(since))
        ));
    }
    if matches!(progress.activity_word.as_deref(), Some("queued" | "gate q")) {
        return Some(format!("{id} ({lane}) waits for a build place. {keep_waiting}"));
    }
    // A live tool call carries both its start and its own name/args (`tool_since` and `active_tool`);
    // `last_tool` stays after a call ends and can name a different call in a concurrent batch. A lane
    // waiting on its own helpers or on the user has no activity to report to its parent.
    if !matches!(progress.activity_word.as_deref(), Some("helper" | "helpers" | "asks you"))
        && let Some(since) = progress.tool_since
    {
        let tool = progress
            .active_tool
            .as_ref()
            .map(|tool| tool_phrase(&tool.name, &tool.args))
            .unwrap_or_else(|| "a tool call".to_owned());
        return Some(format!(
            "{id} ({lane}) is running {tool} for {}. {keep_waiting}",
            age_words(now_ms.saturating_sub(since))
        ));
    }
    None
}

/// How long a helper has been doing one thing, in the words the wait uses.
fn age_words(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs} s")
    } else {
        format!("{} min", secs / 60)
    }
}

/// The command a bash call runs, flattened to one line, or another tool's name.
fn tool_phrase(name: &str, args: &serde_json::Map<String, Value>) -> String {
    let arg = if name == "bash" {
        args.get("command").and_then(Value::as_str).unwrap_or("")
    } else {
        ""
    };
    let first = arg.lines().next().unwrap_or("").trim();
    let flat: String = first.chars().take(60).collect();
    if flat.is_empty() {
        name.to_owned()
    } else {
        flat
    }
}

/// What follows a wait's `Still running:` sentence: the running and free counts of the calling lane's
/// width, empty when the daemon reports no slot it may fill.
pub(super) fn slots_line(spawner: Option<Rc<dyn LaneSpawner>>) -> String {
    spawner
        .and_then(|spawner| spawner.free_width())
        .map(|(running, width)| {
            format!(" {running} running, {} of {width} slots free.", width.saturating_sub(running))
        })
        .unwrap_or_default()
}

/// A child that failed: its message is both its output and its error.
pub(super) fn failed(message: String) -> (ChildStatus, String, Option<String>) {
    (ChildStatus::Failed, message.clone(), Some(message))
}

/// The children a spawn result says never got a lane (`"lane": null`), each as `<id>: <error>`.
/// The call itself succeeded for the children that did launch, so the result is not an error;
/// the card reads these to show the launch that failed.
pub fn launch_errors(details: &Value) -> Vec<String> {
    let results = details.get("results").and_then(Value::as_array);
    details
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|child| child.get("lane").is_some_and(Value::is_null))
        .filter_map(|child| child.get("id").and_then(Value::as_str))
        .map(|id| {
            let error = results
                .into_iter()
                .flatten()
                .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
                .and_then(|row| row.get("error").and_then(Value::as_str))
                .unwrap_or("did not launch");
            format!("{id}: {error}")
        })
        .collect()
}

/// The status word in the `<task-result>` envelope. Fixed: the parent reads the envelope, so it
/// does not follow the theme.
pub fn protocol_word(status: ChildStatus) -> &'static str {
    match status {
        ChildStatus::Running => "running",
        ChildStatus::Completed => "completed",
        ChildStatus::Failed => "failed",
        ChildStatus::Cancelled => "cancelled",
        ChildStatus::Budget => "budget",
    }
}
