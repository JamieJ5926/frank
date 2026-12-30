//! `frank lane revive` and `frank lane revive --batch`: continue a settled lane under a new id, or
//! continue each lane a daemon restart stopped under its own id, and name every lane not continued.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use frank_daemon_control::daemon_out;
use frank_lanes::children::{Revive, Reviver};
use frank_rpc::commands::{self, entries::Op, spawn_lane::SpawnLaneRequest};
use frank_rpc::lane_revival::lane_revive_worktree_refusal;
use frank_rpc::protocol::{LaneBudget, LaneRow, LaneTarget, ServerMsg, lane_revive_refusal};
use frank_types::{LaneState, ThinkingLevel};

use crate::lane_cmd::{
    Failure, call_on, connect, lane_row, lanes_on, print_spawned, transcript_of, unexpected,
};
use crate::lane_out::{BatchJson, LaneExit, RefusedJson};

/// The origin lane's project directory when its row names one (a whitespace-only project
/// names nothing). A revive lands there, not wherever the caller happens to run.
fn project_dir(row: &LaneRow) -> Option<PathBuf> {
    row.project
        .as_deref()
        .map(str::trim)
        .filter(|project| !project.is_empty())
        .map(PathBuf::from)
}

/// The spawn that resumes `row`'s session file `transcript` as a new lane under the same seat and
/// parent, running `text` in `row`'s project when the row names one, else in `cwd`.
/// `require_worktree` refuses the revive when the worktree is gone.
/// The new lane runs `model` at `thinking` when named, else the model and level `row` ran on.
pub fn revive_op(
    row: &LaneRow,
    transcript: PathBuf,
    cwd: PathBuf,
    text: &str,
    require_worktree: bool,
    model: Option<&str>,
    thinking: Option<ThinkingLevel>,
) -> Op {
    let cwd = project_dir(row).unwrap_or(cwd);
    Op::SpawnLane(Box::new(SpawnLaneRequest {
        gate_handoff: row.gate_handoff,
        result_check: row.result_check,
        approval_target: None,
        report_to: None,
        task: text.to_owned(),
        goal: None,
        priority: row.priority.clone(),
        role: (!row.seat.is_empty()).then(|| row.seat.clone()),
        parent: row.parent.clone(),
        starter: None,
        // A revive is not queued in the pool sense.
        queued_at_ms: None,
        target: LaneTarget::Local {
            cwd,
            transcripts: None,
            resume: Some(transcript),
        },
        // A revived write lane stays a write lane, and keeps its name. `branch` covers a row an
        // older daemon wrote, which has no `write`. The daemon runs a lane that resumes a worktree
        // lane's session in a worktree itself, so `isolated` is not asked for here.
        write: row.write || row.branch.is_some(),
        isolated: false,
        shared: false,
        budget: LaneBudget::default(),
        agent: None,
        key: None,
        label: row.label.clone(),
        concurrency: None,
        profile: frank_settings::profile_override(),
        delegable: None,
        experiment: None,
        arm: None,
        plan: None,
        // The daemon takes the source lane's trigger.
        trigger: None,
        width: None,
        width_cap: None,
        reviewers: None,
        context: None,
        // A revived lane's level was capped when it was admitted, so it re-enters uncapped.
        delegation: None,
        thinking: thinking.or_else(|| row.thinking.as_deref().and_then(ThinkingLevel::from_name)),
        // The revived lane keeps the mode its row ran under, as it keeps thinking and model.
        approval_mode: row
            .approval_mode
            .as_deref()
            .and_then(frank_types::ApprovalMode::known),
        // The caller's --model wins, else the model the spawn named, else the model the lane
        // last ran on: `launch_model` when the spawn named one, even if `model` fell back.
        model: model
            .map(str::to_owned)
            .or_else(|| row.launch_model.clone())
            .or_else(|| row.model.clone()),
        model_grants: BTreeMap::new(),
        // The daemon takes the source lane's.
        role_routes: BTreeMap::new(),
        chain: Vec::new(),
        tools: None,
        // A revived reviewer still reviews its origin row's head, so the revive carries it: a
        // second session's running check reads the roster head, and an empty one hides this lane.
        review_head: (!row.review_head.is_empty()).then(|| row.review_head.clone()),
        revive: Some(Revive {
            from: row.lane.clone(),
            by: Reviver::Operator,
            require_worktree,
            // Nobody named the model sent above: it is the one the lane last ran on.
            carried_model: model.is_none() && row.launch_model.is_none() && row.model.is_some(),
        }),
        // The daemon copies the source lane's.
        hub_cwd: None,
        // The daemon copies the source lane's trust, as it copies its profile.
        trust: None,
    }))
}

/// `frank lane revive`: resume a finished lane's session with `text` as a new lane under the same
/// parent and seat. A running lane takes `lane send` instead. The warnings the daemon returns are
/// printed to stderr before the new lane's id.
pub async fn revive(
    trust_override: Option<bool>,
    lane: &str,
    text: &str,
    json: bool,
    require_worktree: bool,
    model: Option<&str>,
    thinking: Option<ThinkingLevel>,
) -> ExitCode {
    let row = match lane_row(trust_override, lane).await {
        Ok(row) => row,
        Err(Failure::Exit(code)) => return code,
        Err(Failure::Input(message)) => {
            eprintln!("frank: {message}");
            return LaneExit::Failed.into();
        }
    };
    if row.state == LaneState::Running {
        eprintln!("frank: lane {lane} is still running: use `frank lane send`");
        return LaneExit::Failed.into();
    }
    let transcript = match transcript_of(&row) {
        Ok(path) => path,
        Err(Failure::Exit(code)) => return code,
        Err(Failure::Input(message)) => {
            eprintln!("frank: {message}");
            return LaneExit::Failed.into();
        }
    };
    // The caller's directory is only the fallback for a row that names no project, so it is
    // read only then: a revive from a deleted caller cwd still lands in its origin's project.
    let cwd = match project_dir(&row) {
        Some(project) => project,
        None => match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(error) => {
                eprintln!("frank: cwd: {error}");
                return LaneExit::Failed.into();
            }
        },
    };
    let op = revive_op(&row, transcript, cwd, text, require_worktree, model, thinking);
    let (mut client, negotiated) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let (true, Some(refusal)) = (
        require_worktree,
        lane_revive_worktree_refusal(negotiated.minor, &negotiated.capabilities),
    ) {
        eprintln!("frank: {refusal}");
        return LaneExit::Failed.into();
    }
    match call_on(&mut client, op).await {
        Ok(ServerMsg::LaneSpawned { lane, warnings, .. }) => {
            for warning in &warnings {
                eprintln!("{warning}");
            }
            print_spawned(*lane, json)
        }
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}

/// The lanes `frank lane revive --batch` sends the daemon: all those a daemon start settled as
/// stopped by the restart. The daemon alone says which it can continue: it rebuilds a gone worktree
/// from the lane's branch, which the row's `revivable` flag does not allow for.
fn restart_casualties(rows: &[LaneRow]) -> Vec<String> {
    rows.iter()
        .filter(|row| row.stopped_by_restart())
        .map(|row| row.lane.clone())
        .collect()
}

/// The text `frank lane revive --batch` prints: a first line with how many of the lanes it tried
/// are running again, then one `not revived` line for each lane it did not revive, with the reason.
fn revive_tally(revived: usize, total: usize, refused: &[(String, String)]) -> String {
    let noun = if total == 1 { "lane" } else { "lanes" };
    let mut text = format!("revived {revived} of {total} {noun}");
    for (lane, reason) in refused {
        text.push_str(&format!(
            "\nnot revived: {lane} ({})",
            reason.lines().next().unwrap_or_default()
        ));
    }
    text
}

/// `frank lane revive --batch`: revive every lane a daemon restart stopped, sending `text` to each,
/// then print the tally. A lane the daemon refuses is named in the tally with its reason, the rest
/// go on, and the run fails. The daemon continues each lane under its own id, in its own recorded
/// directory.
pub async fn revive_batch(trust_override: Option<bool>, text: &str, json: bool) -> ExitCode {
    let (mut client, negotiated) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let Some(refusal) = lane_revive_refusal(negotiated.minor, &negotiated.capabilities) {
        eprintln!("frank: {refusal}");
        return LaneExit::Failed.into();
    }
    let rows = match lanes_on(&mut client).await {
        Ok(rows) => rows,
        Err(code) => return code,
    };
    let casualties = restart_casualties(&rows);
    let total = casualties.len();
    let op = Op::LaneRevive(commands::lane_revive::LaneRevive {
        lanes: casualties,
        text: text.to_owned(),
    });
    let outcomes = match call_on(&mut client, op).await {
        Ok(ServerMsg::LanesRevived { outcomes, .. }) => outcomes,
        Ok(other) => return unexpected(&other),
        Err(code) => return code,
    };
    let mut refused: Vec<(String, String)> = Vec::new();
    let mut revived: Vec<String> = Vec::new();
    for outcome in outcomes {
        match outcome.refused {
            Some(reason) => refused.push((outcome.lane, reason)),
            None => revived.push(outcome.lane),
        }
    }
    let code = if refused.is_empty() {
        LaneExit::Ok
    } else {
        LaneExit::Failed
    };
    let written = if json {
        let batch = BatchJson {
            total,
            revived: revived.iter().map(String::as_str).collect(),
            refused: refused
                .iter()
                .map(|(lane, reason)| RefusedJson {
                    lane: lane.as_str(),
                    reason: reason.as_str(),
                })
                .collect(),
        };
        match serde_json::to_string(&batch) {
            Ok(text) => daemon_out::line(text),
            Err(error) => {
                eprintln!("frank: encode lanes: {error}");
                return LaneExit::Failed.into();
            }
        }
    } else {
        daemon_out::line(revive_tally(revived.len(), total, &refused))
    };
    daemon_out::code(written, code.into())
}

