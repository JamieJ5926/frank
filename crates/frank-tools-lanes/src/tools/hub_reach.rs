//! How a root `hub send` reaches a running lane the hub has no row for.

use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Result, bail};
use serde_json::Value;

use super::HubTool;
use crate::msg::{PlacedSteer, Receipt, send_or_steer};
use crate::tools::task::Subagents;

/// Resolves the root's urgent send and its fallback after the hub's `unknown agent` refusal. A
/// root send that names a running lane is steered there. Any other sender's `to` that the hub
/// cannot resolve is looked up as a lane id on the same hub and mailed to that lane's agent.
/// Anything else keeps the hub's own result.
pub(super) async fn send(
    tool: &HubTool,
    to: &str,
    message: &str,
    reply_to: Option<&str>,
    urgent: bool,
) -> Result<Value> {
    let root = tool.agent == tool.hub.root();
    // The root's urgent send to a running lane steers it. Every other send goes to the hub, which
    // takes one for the root or from a lane to its own parent and refuses the rest. A plain root
    // send to the mirror of a lane another machine runs is steered by `send_or_steer`.
    if root && urgent && let Some(out) = steer_lane(tool, to, message, reply_to)? {
        return Ok(out);
    }
    // Looked up before the send, so a delivered message leaves no failed send in the traffic ring.
    let lane_agent = (!root && tool.hub.resolve(to).is_err())
        .then(|| tool.hub.agent_of_lane(to))
        .flatten();
    let to = lane_agent.as_deref().unwrap_or(to);
    // Off the loop: delivery appends to the inbox and syncs it.
    let sent = send_or_steer(
        Arc::clone(&tool.hub),
        &ToolSteer(tool.subagents.clone()),
        &tool.agent,
        to,
        message,
        reply_to,
        urgent,
    )
    .await;
    let receipts = match sent {
        Ok(receipts) => receipts,
        Err(refusal) => {
            // A root send the hub has no row for reaches a running lane by exact label, then by
            // exact lane id. No match keeps the hub's own `unknown agent` refusal.
            if root
                && refusal == format!("unknown agent: {to}")
                && let Some(out) = steer_lane(tool, to, message, reply_to)?
            {
                return Ok(out);
            }
            return Err(anyhow::Error::msg(refusal));
        }
    };
    Ok(tool.relayed(&receipts, message, reply_to))
}

/// The id of the running lane `to` names: an exact label first, then an exact lane id. Two
/// running lanes on one label is an error naming both ids; no match is `None`.
fn running_lane_for(tool: &HubTool, to: &str) -> Result<Option<String>> {
    let Some(subagents) = &tool.subagents else {
        return Ok(None);
    };
    let Some(spawner) = subagents.lane_spawner() else {
        return Ok(None);
    };
    let lanes = spawner.running_lane_labels();
    let named: Vec<&str> = lanes
        .iter()
        .filter(|(_, label)| !label.is_empty() && label == to)
        .map(|(lane, _)| lane.as_str())
        .collect();
    match named.as_slice() {
        [lane] => return Ok(Some((*lane).to_owned())),
        [] => {}
        ids => bail!("`{to}` names {} running lanes: {}", ids.len(), ids.join(", ")),
    }
    Ok(lanes
        .into_iter()
        .find(|(lane, _)| lane == to)
        .map(|(lane, _)| lane))
}

/// The steer route of this session's lanes, which `msg::send_or_steer` reaches a placed lane's machine
/// through. Without subagents no lane runs here, so no lane is placed and nothing is steered.
struct ToolSteer(Option<Rc<Subagents>>);

impl PlacedSteer for ToolSteer {
    fn placed_remotely(&self, lane: &str) -> bool {
        self.0
            .as_ref()
            .and_then(|subagents| subagents.lane_spawner())
            .is_some_and(|spawner| spawner.placed_remotely(lane))
    }

    fn steer(&self, lane: &str, text: &str) -> Result<(), String> {
        self.0
            .as_ref()
            .and_then(|subagents| subagents.lane_spawner())
            .map(|spawner| spawner.send(lane, text))
            .unwrap_or_else(|| Err(format!("unknown lane {lane}")))
    }
}

/// Delivers the root's `message` to the running lane `to` names through the existing steer
/// route. `Ok(None)` when `to` names no running lane, or the lane stopped before the steer, so
/// the caller keeps the hub's refusal.
fn steer_lane(
    tool: &HubTool,
    to: &str,
    message: &str,
    reply_to: Option<&str>,
) -> Result<Option<Value>> {
    let Some(lane) = running_lane_for(tool, to)? else {
        return Ok(None);
    };
    steer_running(tool, &lane, message, reply_to)
}

/// Delivers the root's `message` to the running lane with id `lane`, through the existing steer route.
/// `Ok(None)` when the lane stopped before the steer, so the caller keeps the hub's result.
fn steer_running(
    tool: &HubTool,
    lane: &str,
    message: &str,
    reply_to: Option<&str>,
) -> Result<Option<Value>> {
    let Some(subagents) = &tool.subagents else {
        return Ok(None);
    };
    // A refusal from the daemon is this send's failed receipt, not a tool error.
    let (delivered, reason) = match subagents.steer_live(lane, Some(lane), message) {
        Ok(None) => return Ok(None),
        Ok(Some(_)) => (true, None),
        Err(error) => (false, Some(format!("{error:#}"))),
    };
    let id = tool
        .hub
        .note(&tool.agent, lane, message, delivered, reason.clone());
    let receipt = Receipt {
        id,
        to: lane.to_owned(),
        delivered,
        reason,
    };
    Ok(Some(tool.relayed(&[receipt], message, reply_to)))
}
