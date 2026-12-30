use anyhow::Result;
use serde_json::{Value, to_value};

use crate::commands::stdio::get_state::GetState;
use crate::port::RpcChat;
use crate::session::state;

/// The idle chat's state.
pub(crate) async fn idle(chat: &impl RpcChat, _: GetState) -> Result<Option<Value>> {
    Ok(Some(to_value(state(chat, false).await?)?))
}
