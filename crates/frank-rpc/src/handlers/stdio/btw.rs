use anyhow::Result;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::commands::stdio::btw::Btw;
use crate::port::RpcChat;

/// Answers a side question on an idle chat.
pub(crate) async fn idle(
    chat: &impl RpcChat,
    Btw { question }: Btw,
    cancel: &CancellationToken,
) -> Result<Option<Value>> {
    Ok(Some(json!({"text": chat.btw(&question, cancel).await?})))
}
