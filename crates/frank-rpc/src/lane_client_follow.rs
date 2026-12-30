//! Following one lane to its terminal row: the async loop behind `LaneClient`'s
//! `LaneSpawner::follow`.

use frank_lanes::children::LaneReport;
use frank_types::{LaneState, moved_to};

use crate::commands::entries::Op;
use crate::commands::{lane_follow, lanes};
use crate::protocol::{LANE_FOLLOW, LaneRow, RowKind, ServerMsg};

use super::lane_client_wait::Wait;
use super::{CallError, LaneClient, exchange, find_lane};

pub(super) async fn follow(client: &LaneClient, lane: &str) -> Result<LaneReport, String> {
    // A daemon that names `lane_follow` answers once the lane settles, on one connection that
    // waits as long as the lane runs. The wait is async on this runtime, so the caller keeps
    // polling cancel, the progress tick and the run's deadline meanwhile; dropping this future
    // drops the connection, which ends the wait. One daemon that does not name it is polled,
    // and is asked only once.
    let mut named = true;
    // A lane moved to another machine is followed to its successor.
    let mut lane = lane.to_owned();
    // The end of the redial window of the current outage.
    let mut until: Option<tokio::time::Instant> = None;
    loop {
        let op = if named {
            Op::LaneFollow(lane_follow::LaneFollow { lane: lane.clone() })
        } else {
            Op::Lanes(lanes::Lanes {
                lane: Some(lane.clone()),
                running_or_under: None,
            })
        };
        let sent = tokio::time::Instant::now();
        let answer = match exchange(
            &client.connector,
            op,
            Wait::Each(client.timeout),
            (!named).then_some(Wait::Each(client.timeout)),
            client.max_reply_bytes,
            named.then_some(LANE_FOLLOW),
            client.root.clone(),
        )
        .await
        {
            Ok(Some(answer)) => answer,
            Ok(None) => {
                named = false;
                continue;
            }
            // LaneFollow carries only the lane id and answers once with the settled row, so
            // sending it again replays nothing; a restarted daemon may first answer Running,
            // which the loop already polls.
            Err(error @ CallError::Transport(_)) => {
                if sent.elapsed() >= client.reattach {
                    until = None;
                }
                let until_at = *until
                    .get_or_insert_with(|| tokio::time::Instant::now() + client.reattach);
                if tokio::time::Instant::now() >= until_at {
                    return Err(error.to_string());
                }
                tokio::time::sleep(client.poll).await;
                continue;
            }
            Err(error) => return Err(error.to_string()),
        };
        // An answer ends the outage: the next cut gets a window of its own.
        until = None;
        let row = match answer {
            // A named answer is the row of the lane the daemon settled, which is a restart when it failed.
            ServerMsg::Lanes { lanes, .. } if named => lanes.into_iter().find(|row| row.kind == RowKind::Lane),
            ServerMsg::Lanes { lanes, .. } => find_lane(lanes, &lane),
            ServerMsg::Error { message, .. } => return Err(message),
            other => {
                return Err(format!("lane {lane}: unexpected follow reply {other:?}"));
            }
        };
        let row = match row {
            Some(row) => row,
            None => return Err(format!("lane {lane} is no longer on the daemon")),
        };
        lane.clone_from(&row.lane);
        match row.state {
            // A running answer comes back only when the lane was not live in this process
            // (or was not yet settled); the poll interval keeps that edge from spinning.
            LaneState::Running => tokio::time::sleep(client.poll).await,
            LaneState::Unknown => {
                return Err(format!("lane {lane}: state {}", row.state.as_str()));
            }
            state => {
                let moved = (state == LaneState::Cancelled)
                    .then(|| row.error.as_deref().and_then(moved_to))
                    .flatten();
                match moved {
                    Some(named) => {
                        lane = row.successor.clone().unwrap_or_else(|| named.to_owned());
                    }
                    None => return Ok(report(row, state)),
                }
            }
        }
    }
}

fn report(row: LaneRow, state: LaneState) -> LaneReport {
    LaneReport {
        lane: row.lane,
        model: row.model,
        state,
        write: row.write,
        output: row.report,
        error: row.error,
        tokens: row.tokens,
        cost_micros: row.cost_micros,
        turns: row.turns,
        tools: row.tools,
        last_tool: row.last_tool,
        data: row.data,
        calls: row.calls,
        transcript: row.transcript,
    }
}
