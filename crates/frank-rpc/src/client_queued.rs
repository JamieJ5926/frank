//! `Client::prompt_queued`: the write behind `frank daemon send --no-wait`. It lives beside
//! `client.rs` so that file stays within its line budget.

use crate::client::{Client, ClientError, daemon_refusal, unexpected};
use crate::commands::entries::Op;
use crate::commands::{prompt, status};
use crate::protocol::ServerMsg;
use crate::transport::Transport;

impl<T: Transport> Client<T> {
    /// Write one prompt and return once the daemon has taken it, without waiting for the turn that
    /// runs it. An accepted prompt gets no reply, so a `Status` request follows it: the daemon
    /// answers one connection's requests in order, so the status reply means the prompt was read.
    /// A refusal the daemon sent for the prompt comes back first and is returned as its
    /// [`ClientError::Daemon`] (or the bad-record error `daemon_refusal` maps it to).
    pub async fn prompt_queued(&mut self, text: &str) -> Result<(), ClientError> {
        self.hello().await?;
        self.send(Op::Prompt(prompt::Prompt {
            text: text.to_owned(),
            client_id: None,
        }))
        .await?;
        match self.call(Op::Status(status::Status {})).await? {
            ServerMsg::DaemonStatus { .. } => Ok(()),
            ServerMsg::Error { code, message, .. } => Err(daemon_refusal(code, message)),
            other => Err(unexpected("a daemon status reply", &other)),
        }
    }
}
