//! `Client::close`, the client side of `frank daemon close`. It lives beside `client.rs` so that
//! file stays within its bloat row.

use crate::client::{Client, ClientError, unexpected};
use crate::commands::close;
use crate::commands::entries::Op;
use crate::protocol::ServerMsg;
use crate::transport::Transport;

impl<T: Transport> Client<T> {
    /// Handshake, then end `session` for good: it leaves the daemon's table and its file stays.
    pub async fn close(&mut self, session: &str) -> Result<(), ClientError> {
        self.hello().await?;
        let op = Op::Close(close::Close {
            session: session.to_owned(),
        });
        match self.call(op).await? {
            ServerMsg::Ok { .. } => Ok(()),
            other => Err(unexpected("an ok reply to close", &other)),
        }
    }
}
