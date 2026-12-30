use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;

use crate::client::ClientError;
use crate::host::{call_timed_out, configured_call_deadline};

/// Runs one step under `rpc.callTimeoutSecs`, the deadline a chat call waits under: the hello
/// ahead of an open or attach, or the hello and the session list together. Without it a daemon that holds the request leaves the client
/// waiting forever. The open and attach requests themselves wait under [`Silence`] instead.
pub(crate) async fn bind_within_deadline<T>(
    work: impl Future<Output = Result<T, ClientError>>,
) -> Result<T, ClientError> {
    match configured_call_deadline() {
        Some(limit) => tokio::time::timeout(limit, work)
            .await
            .unwrap_or_else(|_| Err(call_timed_out())),
        None => work.await,
    }
}

/// The deadline of an open or attach request: it bounds the daemon's silence, not the wait. The
/// daemon holds that reply while a command (a compaction) holds the chat, and goes on answering
/// the connection meanwhile. So after half the limit with nothing heard the caller probes with one
/// `status` request, every answer restarts the limit, and a whole limit of silence gives up.
pub(crate) struct Silence {
    limit: Duration,
    deadline: Instant,
    probe_at: Instant,
}

impl Silence {
    pub(crate) fn new(limit: Duration) -> Self {
        let now = Instant::now();
        Self {
            limit,
            deadline: now + limit,
            probe_at: now + limit / 2,
        }
    }

    /// The daemon said something.
    pub(crate) fn heard(&mut self) {
        *self = Self::new(self.limit);
    }

    /// A probe got no answer and never will: try again later, under the same deadline.
    pub(crate) fn defer(&mut self) {
        self.probe_at = Instant::now() + self.limit / 2;
    }

    /// When to stop waiting and act: the deadline while a probe is outstanding, else the next
    /// probe if that comes first.
    pub(crate) fn wake(&self, probing: bool) -> Instant {
        if probing {
            self.deadline
        } else {
            self.probe_at.min(self.deadline)
        }
    }

    pub(crate) fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }
}
