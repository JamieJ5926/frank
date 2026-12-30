//! `frank lane forget`: remove one settled lane from the roster into the archive.

use std::process::ExitCode;

use frank_rpc::commands::{self, entries::Op};
use frank_rpc::protocol::{ServerMsg, lane_forget_refusal};

use crate::lane_cmd::{ack, call_on, connect, unexpected};

/// `frank lane forget`: remove one settled lane from the roster into the archive.
pub async fn forget(trust_override: Option<bool>, lane: &str, json: bool) -> ExitCode {
    let (mut client, negotiated) = match connect(trust_override).await {
        Ok(connected) => connected,
        Err(code) => return code,
    };
    if let Some(refusal) = lane_forget_refusal(negotiated.minor, &negotiated.capabilities) {
        eprintln!("frank: {refusal}");
        return ExitCode::FAILURE;
    }
    let op = Op::LaneForget(commands::lane_forget::LaneForget {
        lane: lane.to_owned(),
    });
    match call_on(&mut client, op).await {
        Ok(ServerMsg::Ok { .. }) => ack(lane, "forgotten", json),
        Ok(other) => unexpected(&other),
        Err(code) => code,
    }
}
