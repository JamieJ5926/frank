//! `frank lane move`: stop one running lane here and continue it on another machine.

use std::process::ExitCode;

use frank_rpc::commands::{self, entries::Op};
use frank_rpc::protocol::{ServerMsg, lane_move_refusal};

use crate::lane_cmd::{call_on, connect, print_spawned, unexpected};

/// `frank lane move`: move one running lane to `machine`, then print the new lane's row as `spawn` does.
pub async fn move_lane(
    trust_override: Option<bool>,
    lane: &str,
    machine: &str,
    json: bool,
) -> ExitCode {
    let (mut client, negotiated) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let Some(refusal) = lane_move_refusal(negotiated.minor, &negotiated.capabilities) {
        eprintln!("frank: {refusal}");
        return ExitCode::FAILURE;
    }
    let op = Op::LaneMove(commands::lane_move::LaneMove {
        lane: lane.to_owned(),
        machine: machine.to_owned(),
        session: None,
    });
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
