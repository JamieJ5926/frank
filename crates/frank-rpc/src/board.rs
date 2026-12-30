//! The daemon's task board as a chat in another process sees it: one blocking call per board
//! operation, on the same socket and handshake `task` spawns its lanes on.
//!
//! Source: none. The shape is `LaneClient`'s (`crate::lane_client`): a chat's tools act on the
//! daemon over the wire, so the board they act on is the one the daemon's lanes act on.

use std::path::PathBuf;
use std::time::Duration;

use frank_lanes::board::{BoardLink, Call, View};

use crate::commands::board;
use crate::commands::entries::Op;
use crate::daemon::DaemonPaths;
use crate::lane_client::{Connector, request_within};
use crate::protocol::ServerMsg;

/// The board a chat reaches over the daemon socket.
pub struct WireBoard {
    paths: DaemonPaths,
    timeout: Duration,
    max_reply_bytes: usize,
}

impl WireBoard {
    /// `timeout` bounds how long the daemon may take to answer one board call, and
    /// `max_reply_bytes` caps one reply line (`rpc.replyMaxBytes`).
    pub fn new(paths: DaemonPaths, timeout: Duration, max_reply_bytes: usize) -> Self {
        Self {
            paths,
            timeout,
            max_reply_bytes,
        }
    }

    pub fn socket(&self) -> PathBuf {
        self.paths.socket()
    }
}

impl BoardLink for WireBoard {
    fn call(&self, parent: &str, lane: &str, call: Call) -> Result<Vec<View>, String> {
        let op = Op::Board(board::Board {
            parent: parent.to_owned(),
            lane: lane.to_owned(),
            call,
        });
        let answer = request_within(
            &Connector::Local(self.paths.socket()),
            op,
            self.timeout,
            self.max_reply_bytes,
        )
        .map_err(|error| error.to_string())?;
        match answer {
            ServerMsg::Board { tasks, .. } => Ok(tasks),
            other => Err(format!("unexpected board reply {other:?}")),
        }
    }
}
